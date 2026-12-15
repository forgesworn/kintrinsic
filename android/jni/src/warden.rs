//! The Android warden core: the shared decide/verify brain wired to file-backed
//! stores, ready to be driven over JNI. Enforcement (suspend/lock/usage) is
//! Kotlin's job (port-spec §3); this side owns verify + schedule/budget +
//! the fail-closed decision, single-sourced with the Linux warden.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use charter_primitives::kinds::CHARTER_DEVICE_CLAUSE;
use charter_primitives::{NostrEvent, PubKey};
use charter_proto::ClausePayload;
use charter_proto::StatusPayload;
use charter_schedule::clause::WeekStart;
use charter_schedule::enforcer::{
    enforcement_tz_of, AuditKind, EnforcerEffect, LockReason, WarnLevel,
};
use charter_schedule::extension::ExtensionLedger;
use charter_schedule::usage::{Activity, UsageLedger};
use charter_schedule::{GrantBudget, GrantSchedule};
use charter_spine::child_policy::PolicySource;
use charter_spine::enactors::{AppOpenEnactor, TimeExtendEnactor};
use charter_spine::enforcer_runtime::EnforcerRuntime as SpineEnforcerRuntime;
use charter_spine::lifecycle::RequestRecord;
use charter_spine::multi_child::ExtensionInbox;
use charter_spine::ports::NullEventSink;
use charter_spine::{Broker, EnactorRegistry};
use charter_sys::persistence::{
    ChildClauseStore, ChildClauses, ClauseStore, CuratorListStore, ExtensionStore, PairingStore,
    RealChildClauseStore, RealClauseStore, RealConsumedIdStore, RealCuratorListStore,
    RealExtensionStore, RealPairingStore, RealPendingStore, RealUsageStore, UsageStore,
};
use charter_sys::signer::{MachineSigner, RealMachineSigner};
use charter_transport::pairing::{pin_from_connect, Pairing, PairingError};

use crate::dto;
use crate::relay::{AndroidTransportFacade, OsEntropy, WardenRelay};
use crate::system::AndroidSystem;

/// The Android broker: the SAME spine as charterd, over Android's system
/// composition and the shared relay transport.
pub type AndroidBroker = Broker<AndroidSystem, AndroidTransportFacade, OsEntropy>;

/// Max seconds a single tick may credit — a clock step, doze gap, or a
/// suspend/resume must never credit as a burst (I14; runtime.rs:810-829).
const MAX_TICK_ELAPSED_SECS: i64 = 300;

/// The most refused-clause ids the own clause path counts for STATUS
/// `pairingFloorRefusals`, as the broker does.
const MAX_PAIRING_FLOOR_REFUSALS: usize = 256;

/// STATUS heartbeat: emit on displayable state change OR every 60s
/// (status_emit.rs:60-76). Its absence is the guardian's wipe-detection tell.
const STATUS_HEARTBEAT_SECS: u64 = 60;

/// How many reads of the debugging clause in a row may fail with an I/O error
/// and still answer HOLD: holds 1, 2 and 3 are allowed, the 4th in a row
/// blocks. Bounds a window that would otherwise never close on a store that
/// stays unreadable.
const MAX_DEBUGGING_HOLDS: u32 = 3;

/// In-memory (never persisted) memory of the debugging answer, so an I/O
/// error on the clause store can be answered without trusting it for ever.
#[derive(Default)]
struct DebuggingMemory {
    /// The last answer a successful read produced (`None` since process start).
    last: Option<i64>,
    /// I/O-error reads answered HOLD in a row.
    holds: u32,
}

impl DebuggingMemory {
    /// A successful read: record its answer and reset the hold count.
    fn record(&mut self, answer: i64) -> i64 {
        self.last = Some(answer);
        self.holds = 0;
        answer
    }

    /// An I/O-type read error at `now_unix`: BLOCKED if the last answer was
    /// blocked or an allowed `until` that has since passed, else HOLD for at
    /// most [`MAX_DEBUGGING_HOLDS`] reads in a row.
    fn on_read_error(&mut self, now_unix: i64) -> i64 {
        use crate::{DEBUGGING_BLOCKED, DEBUGGING_HOLD};
        let blocked = match self.last {
            Some(DEBUGGING_BLOCKED) => true,
            Some(until) if until > 0 => until <= now_unix,
            _ => false,
        };
        if blocked {
            self.last = Some(DEBUGGING_BLOCKED);
            return DEBUGGING_BLOCKED;
        }
        self.holds = self.holds.saturating_add(1);
        if self.holds > MAX_DEBUGGING_HOLDS {
            self.last = Some(DEBUGGING_BLOCKED);
            DEBUGGING_BLOCKED
        } else {
            DEBUGGING_HOLD
        }
    }
}

/// `true` if a clause-store error says the stored clause's CONTENT is bad (it
/// read but will not parse or is not UTF-8) rather than that the store could
/// not be read. `fsutil::read_json` reports a parse failure as
/// `Io("parse: …")` and a non-UTF-8 file as the `read_to_string` InvalidData
/// message; a pinned test fails loudly if either wording changes.
fn clause_error_is_malformed(e: &charter_sys::error::SysError) -> bool {
    matches!(e, charter_sys::error::SysError::Io(m)
        if m.starts_with("parse: ") || m.contains("valid UTF-8"))
}

/// Our own applicationId — the only package a self-update clause may target.
const OWN_PACKAGE: &str = "org.forgesworn.charter";

/// Staged bring-up (port-spec §3.8; enforce_mode.rs). Unrecognized → Enforce.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EnforceMode {
    /// Compute + audit; apply nothing (no suspend, no lock).
    Observe,
    /// Suspend/thaw only; no lock surface.
    FreezeOnly,
    /// Full enforcement. Production default.
    Enforce,
}

impl EnforceMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "observe" | "Observe" => EnforceMode::Observe,
            "freeze-only" | "FreezeOnly" | "freezeOnly" => EnforceMode::FreezeOnly,
            _ => EnforceMode::Enforce, // fail-closed default
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            EnforceMode::Observe => "observe",
            EnforceMode::FreezeOnly => "freezeOnly",
            EnforceMode::Enforce => "enforce",
        }
    }
}

/// The last local-link generation handed out, process-wide: a new `Warden`
/// (`charterShutdown` then `charterInit`) never reuses a generation an old
/// one's link may still be ingesting under.
static LINK_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A live gift, as the tick routes it.
pub struct GiftNow {
    /// Namespaced so it can never collide with a reqId in the ledger.
    pub id: String,
    /// The gift's own id, to retire it once the ledger holding it is saved.
    pub gift_id: String,
    pub minutes: u16,
    /// The bucket it tops up, verbatim from the wire.
    pub group_id: Option<String>,
    /// The named time it buys (§Times), verbatim from the wire.
    pub time: Option<String>,
}

/// What a 10-/1-minute warning says about times: which time the ward is in
/// and what follows. Both `None` for a ward that uses no times, so the warning
/// payload is byte-identical to a pre-times one.
#[derive(Default)]
struct WarnCtx {
    time: Option<String>,
    then: Option<String>,
}

impl WarnCtx {
    fn for_verdict(
        v: &crate::times::Verdict,
        schedule: Option<&GrantSchedule>,
        times: Option<&charter_proto::GrantTimes>,
        extension: &ExtensionLedger,
        now: i64,
    ) -> WarnCtx {
        let tagged = schedule.is_some_and(crate::times::has_tagged_window);
        if v.active_time.is_none() && !tagged {
            return WarnCtx::default();
        }
        let time = v
            .active_time
            .as_deref()
            .map(|id| crate::times::label_of(times, Some(id)));
        let then = match (&v.run, &v.status) {
            // A pool-run span ends when the pool does; nothing opens behind it.
            (crate::times::Run::NamedPool(_), _) => Some("locked".to_string()),
            // The window is what is running out (not the budget): say what the
            // schedule does at the span's end.
            (
                crate::times::Run::Window,
                Some(charter_schedule::TimedStatus::Open { span_end, .. }),
            ) if v.rem.budget_secs < 0 || v.rem.schedule_secs <= v.rem.budget_secs => {
                schedule.map(|s| crate::times::then_label(s, times, extension, *span_end))
            }
            _ => None,
        };
        let _ = now;
        WarnCtx { time, then }
    }
}

/// The clauses one assessment reads, resolved once so a tick's decision is
/// internally consistent.
struct TimesCtx {
    schedule: Option<GrantSchedule>,
    budget: Option<GrantBudget>,
    /// `None` = no usable `times` clause (absent, unparseable, `v` too high):
    /// every tagged window locks.
    times: Option<charter_proto::GrantTimes>,
}

impl TimesCtx {
    fn from_clauses(found: &ChildClauses, fallback_tz: &str) -> TimesCtx {
        let (schedule, budget) = resolve_effective(found, fallback_tz);
        TimesCtx {
            schedule,
            budget,
            times: times_from(&found.clauses),
        }
    }
}

/// The clause kinds that make a ward configured: anything the warden enforces
/// on the device. Not gift, update, lifeline or stand-down (a stand-down still
/// locks, but lapses by tonight and latches nothing), nor learning, listening,
/// alwaysavailable, maintenance or debugging, which only loosen or report.
const ENFORCEABLE_KINDS: [charter_proto::ClauseKind; 9] = [
    charter_proto::ClauseKind::Schedule,
    charter_proto::ClauseKind::Budget,
    charter_proto::ClauseKind::Buckets,
    charter_proto::ClauseKind::Times,
    charter_proto::ClauseKind::Apps,
    charter_proto::ClauseKind::AppRules,
    charter_proto::ClauseKind::Content,
    charter_proto::ClauseKind::Connections,
    charter_proto::ClauseKind::Tethering,
];

/// Whether any enforceable clause is stored for the ward, readable or not
/// ([`ENFORCEABLE_KINDS`]): a family that set only blocked apps or web rules
/// has a charter as surely as one that set hours.
fn any_enforceable(stored: &[u16]) -> bool {
    ENFORCEABLE_KINDS
        .iter()
        .any(|k| stored.contains(&k.store_key()))
}

/// How long a url update the platform refused for good waits before it is
/// tried again: the same six hours the Linux warden keeps.
const TERMINAL_RETRY_SECS: u64 = 6 * 3600;

/// The lock reason while usage access is off on a metered ward.
pub(crate) const USAGE_ACCESS_REASON: &str = "usage-access";
/// How long usage access may be off on a metered ward before the lock stands
/// in for the meter it stopped.
const USAGE_ACCESS_GRACE_SECS: i64 = 120;

/// The lock reason while a ledger will not read on a ward with a budget or
/// groups, and no copy of it is held in memory.
pub(crate) const LEDGER_UNREADABLE_REASON: &str = "ledger-unreadable";
/// How long an unreadable ledger is waited out before the lock stands in for
/// the limits it carries.
const LEDGER_GRACE_SECS: i64 = 120;
/// How long reads may keep failing before the unreadable file is moved aside
/// and a fresh ledger starts.
const LEDGER_MOVE_ASIDE_SECS: i64 = 600;

/// Every clause kind, to name a store key in STATUS.
const ALL_KINDS: [charter_proto::ClauseKind; 18] = [
    charter_proto::ClauseKind::Schedule,
    charter_proto::ClauseKind::Budget,
    charter_proto::ClauseKind::Content,
    charter_proto::ClauseKind::Apps,
    charter_proto::ClauseKind::Learning,
    charter_proto::ClauseKind::AppRules,
    charter_proto::ClauseKind::Tethering,
    charter_proto::ClauseKind::Update,
    charter_proto::ClauseKind::Lifeline,
    charter_proto::ClauseKind::Buckets,
    charter_proto::ClauseKind::Gift,
    charter_proto::ClauseKind::Maintenance,
    charter_proto::ClauseKind::StandDown,
    charter_proto::ClauseKind::Listening,
    charter_proto::ClauseKind::AlwaysAvailable,
    charter_proto::ClauseKind::Debugging,
    charter_proto::ClauseKind::Times,
    charter_proto::ClauseKind::Connections,
];

/// A store key's wire name (the clause's `kind`), or the number for one this
/// build does not know.
fn kind_name(key: u16) -> String {
    ALL_KINDS
        .iter()
        .find(|k| k.store_key() == key)
        .and_then(|k| serde_json::to_value(k).ok())
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| key.to_string())
}

/// What a stored ledger snapshot comes back as: `Some(Some(ledger))` restored,
/// `Some(None)` start a fresh one (none stored, or a damaged one now copied
/// aside as `<file>.bad-<now>`), `None` hold: it could not be read, or a
/// damaged one could not be copied aside, so nothing may be written over it.
fn restore_ledger<T>(
    base: &std::path::Path,
    file: &str,
    loaded: charter_sys::SysResult<Option<String>>,
    now: i64,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<Option<T>> {
    match loaded {
        Ok(None) => Some(None),
        Ok(Some(raw)) => match parse(&raw) {
            Some(l) => Some(Some(l)),
            None => {
                let aside = base.join(format!("{file}.bad-{now}"));
                match std::fs::write(&aside, raw.as_bytes()) {
                    Ok(()) => {
                        eprintln!("charter: {file} is damaged; kept aside, starting afresh");
                        Some(None)
                    }
                    Err(e) => {
                        eprintln!("charter: {file} is damaged and could not be kept aside ({:?}); holding", e.kind());
                        None
                    }
                }
            }
        },
        Err(_) => {
            eprintln!("charter: {file} could not be read; holding and retrying");
            None
        }
    }
}

/// Whose the stored usage and extension ledgers are: `<guardian> <subject>
/// <paired_at>`, so another family's are never restored.
fn ledger_owner_path(base: &Path) -> PathBuf {
    base.join("ledger-owner")
}

/// Set when the ledgers were restored with their owner record lost: the day
/// (ledger tz) the usage may be kept to. Nothing records whose they are, so
/// at that day's end the usage starts afresh.
fn usage_provisional_path(base: &Path) -> PathBuf {
    base.join("ledger-provisional")
}

/// Where today's usage-access off-time is kept: `<day> <secs>`.
fn usage_access_spent_path(base: &Path) -> PathBuf {
    base.join("usage-access-off")
}

/// Today's usage-access off-time as last saved. Missing or unreadable is
/// none spent: the meter it guards has its own records.
fn load_usage_access_spent(base: &Path) -> (String, i64) {
    std::fs::read_to_string(usage_access_spent_path(base))
        .ok()
        .and_then(|s| {
            let (day, secs) = s.trim().split_once(' ')?;
            Some((day.to_string(), secs.parse().ok()?))
        })
        .unwrap_or_default()
}

fn save_usage_access_spent(base: &Path, spent: &(String, i64)) {
    let path = usage_access_spent_path(base);
    let tmp = path.with_extension("tmp");
    let body = format!("{} {}", spent.0, spent.1);
    if std::fs::write(&tmp, body)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .is_err()
    {
        eprintln!("charter: could not save the usage-access off-time");
    }
}

/// The marker that persists `ever_configured` across restarts.
fn ever_configured_path(base: &std::path::Path) -> PathBuf {
    base.join("ever_configured")
}

/// The persisted latch. A marker that exists, or cannot be checked, reads as
/// set: the strict direction, since it only keeps restrictions up.
fn load_ever_configured(base: &std::path::Path) -> bool {
    match std::fs::metadata(ever_configured_path(base)) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// The `times` clause out of the clauses already read this tick. Unparseable or
/// a `v` this build does not implement reads as ABSENT, not as an error: the
/// fail direction for a clause we cannot read is that every tagged window locks.
fn times_from(clauses: &[(u16, String)]) -> Option<charter_proto::GrantTimes> {
    let key = charter_proto::ClauseKind::Times.store_key();
    clauses
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, body)| charter_proto::GrantTimes::parse_or_absent(body))
}

/// Land a time-typed grant or gift (§Times), returning the minutes to announce.
///
/// The OPPOSITE of an unknown `groupId`, which falls back to whole-device
/// routing: an unknown `time` enacts NO extra time (a loosening with an
/// unenforceable posture fails safe). The minutes are still stored under the id
/// as given, so a `times` clause arriving later the same day honours them, but
/// nothing is announced and nothing runs until the device defines the id.
/// `"free"` is Free time's own id and routes like an untyped grant.
#[allow(clippy::too_many_arguments)]
fn land_typed(
    e: &mut ExtensionLedger,
    used: Option<(u64, u64)>,
    now: i64,
    req_id: &str,
    minutes: u16,
    time: &str,
    known: &dyn Fn(&str) -> bool,
    schedule_closed: bool,
) -> u32 {
    if time == charter_proto::FREE_TIME_ID {
        let dim = if schedule_closed {
            charter_schedule::Dimension::Schedule
        } else {
            charter_schedule::Dimension::Budget
        };
        return if apply_device(e, used, now, req_id, minutes, dim) {
            minutes as u32
        } else {
            0
        };
    }
    if e.apply_time(now, req_id, minutes, time) && known(time) {
        minutes as u32
    } else {
        0
    }
}

/// Land a whole-device grant. A budget one newly landed records where usage
/// stood ([`ExtensionLedger::note_budget_baseline`], the first of the day
/// only), so a grant to a ward already past a lowered allowance buys the
/// minutes it says. `used` is `(today, week)` in seconds.
fn apply_device(
    e: &mut ExtensionLedger,
    used: Option<(u64, u64)>,
    now: i64,
    req_id: &str,
    minutes: u16,
    dim: charter_schedule::Dimension,
) -> bool {
    let newly = e.apply(now, req_id, minutes, dim);
    if newly && dim == charter_schedule::Dimension::Budget {
        if let Some((today, week)) = used {
            e.note_budget_baseline(now, today, week);
        }
    }
    newly
}

/// The whole warden. One per process; behind a global Mutex — the single-writer
/// discipline the file stores assume (persistence.rs:408-414).
pub struct Warden {
    // `base` + `consumed` + `pending` back the request/grant broker (time-extend
    // asks, install.apk) landing in the next increment; kept now so the store
    // wiring and single-writer discipline are established once.
    #[allow(dead_code)]
    base: PathBuf,
    signer: RealMachineSigner,
    #[allow(dead_code)]
    consumed: RealConsumedIdStore,
    #[allow(dead_code)]
    pending: RealPendingStore,
    child_clauses: RealChildClauseStore,
    /// Cached, signature-verified curator web-content lists (the broker
    /// refreshes these); [`Warden::web_dns_plan`]'s evaluator input.
    curator_lists: RealCuratorListStore,
    usage_store: RealUsageStore,
    extension_store: RealExtensionStore,
    /// The exact snapshot bytes last written to each store, so a tick that
    /// changed nothing writes nothing — see [`Warden::persist_ledgers`].
    /// `None` means "unknown, write on the next tick".
    usage_written: Option<String>,
    extension_written: Option<String>,
    pairing: RealPairingStore,

    guardian: Option<PubKey>,
    subject: Option<PubKey>,
    relays: Vec<String>,
    battery_settings: Option<charter_transport::relay_config::BatterySettings>,
    /// When the CURRENT pairing was established (unix secs; 0 = unknown/legacy).
    /// A RELEASE dated before this predates the current pairing epoch — even
    /// if signed by the same guardian, it is a stale replay of an EARLIER
    /// decision the guardian has since superseded by re-pairing, not a fresh
    /// instruction (issue #49 sibling — found live 2026-07-22: a re-paired
    /// device kept getting un-paired by its own prior release, redelivered
    /// within the 48h lookback/freshness window).
    paired_at: u64,
    /// The raw machine scalar — the NIP-44 ECDH + BIP-340 key the transport
    /// seals/signs with (signer.rs:133-137; same file as the signer's key).
    ///
    /// `Zeroizing` so the bytes are wiped when the warden drops, rather than
    /// left in a freed heap page for the process lifetime (S12, review
    /// 2026-08-07). Exploiting a leftover needs a memory-read primitive — root,
    /// or a second bug — so this is depth, not a fix for anything reachable;
    /// it costs one wrapper type and removes a copy that had no reason to
    /// outlive its owner. Derefs to `[u8; 32]`, so every caller is unchanged.
    ///
    /// `None` when the key could not be loaded (M6): the warden runs degraded
    /// — enforcing its cached clauses with no transport — until a retry
    /// loads it. `signer` then answers the zero pubkey, which cannot sign.
    machine_sk: Option<zeroize::Zeroizing<[u8; 32]>>,
    /// Why the machine key would not load, while it will not. Reported on
    /// `InitResult` and, as `transportUnavailable`, on STATUS.
    key_error: Option<String>,
    /// Why the pairing record would not READ at init, while it will not (F2).
    ///
    /// An unreadable pairing is not an absent one. Reading it as "unpaired"
    /// used to stand the install lock down for the life of the process (an
    /// EIO at boot was enough), and let the device be pinned to a new
    /// guardian over the top of the real one. While this is `Some` the warden
    /// reports itself PAIRED (so Kotlin keeps the install lock and the Device
    /// Owner restrictions up), refuses every pairing change, and retries the
    /// read on each slow poll ([`Warden::retry_pairing`]).
    pairing_error: Option<String>,
    /// The live relay facade; `None` until paired with ≥1 relay (or when the
    /// build carries no relay feature — host mock tests inject one). Behind an
    /// `Arc` so the poll orchestrator clones it out and runs the network half
    /// WITHOUT holding the global warden lock.
    relay: Option<std::sync::Arc<dyn WardenRelay>>,
    /// Last emitted STATUS, for change-or-heartbeat throttling (I19).
    last_status: Option<StatusPayload>,
    /// The device's installed launchable apps (pkg + label), set by Kotlin each
    /// slow tick; ridden on STATUS so the guardian can pick apps to control by
    /// name (D3). Empty until Kotlin reports them.
    installed_apps: Vec<charter_proto::AppRef>,
    /// The account of the last guardian-opened install window, computed by
    /// Kotlin (only the platform knows package install times) from the span
    /// this side tracks. Ridden on STATUS. `None` until a window has happened.
    install_window: Option<charter_proto::InstallWindowReport>,
    /// This build's own versionCode (from Kotlin BuildConfig) — reported in
    /// STATUS and compared against the `update` clause (#44). 0 = unknown.
    app_version_code: u64,
    /// This build's human versionName ("0.6.12"), set by Kotlin at init and
    /// reported in STATUS so the guardian can name what each ward runs.
    /// Empty = unknown (omitted from STATUS).
    app_version_name: String,
    /// What the platform last said about DISALLOW_DEBUGGING_FEATURES, as
    /// Kotlin read it back after its debugging step: `Some(true)` = not set
    /// (adb allowed). STATUS `debuggingOpen`; `None` (absent) until Kotlin
    /// reports it, or while the restrictions will not read.
    debugging_open: Option<bool>,
    /// What the debugging answer was, and how many I/O-error holds in a row —
    /// see [`DebuggingMemory`]. Interior mutability because
    /// [`Warden::debugging_until`] takes `&self`.
    debugging_memory: Mutex<DebuggingMemory>,
    /// Consecutive broker rounds that reached no relay at all — STATUS
    /// `relayUnreachablePolls` (absent while 0), charterd's counter.
    consecutive_unreachable: u32,
    /// Distinct clause events this warden's own clause path refused as
    /// issued before its pairing (at most [`MAX_PAIRING_FLOOR_REFUSALS`]),
    /// for STATUS beside the broker's own count.
    floor_refused: std::collections::BTreeSet<charter_primitives::EventId>,
    /// When this warden's own inbox read last covered its whole window
    /// (`<base>/poll-cursor`, kept across restarts): the next `since` is
    /// `nip59::poll_since` from it. Moves only on a complete read.
    last_ok_poll: Option<u64>,
    /// The poll window's state as last logged, `(incomplete, flooded
    /// seconds)`, so a change is logged once rather than every round.
    poll_window_logged: (bool, u32),
    /// A `clockSteppedBackFrom` stamp whose STATUS reached no relay, carried
    /// until one lands (`status_emit::clock_stepped_back_from`). Memory only:
    /// after a restart nothing is carried, and the guardian keeps its older,
    /// higher-`ts` status as current — the fail-safe direction.
    status_step_undelivered: Option<u64>,
    /// The STATUS `seq` counter (R2-2/R2-3): the arithmetic is core's
    /// `StatusSeq`, the storage is `<base>/status-seq`, written before each
    /// publish so the sequence survives a restart and a clock set back.
    status_seq: charter_spine::status_emit::StatusSeq,
    /// QR-onboarding echo: `(token, expires_unix)` from the scanned pairing
    /// URI, stamped on STATUS until it expires so the guardian app can match
    /// the device that scanned its QR (then never again).
    pair_token: Option<(String, u64)>,
    /// The boot-gap watch (S1): the platform boot counter this warden last
    /// ran under, and the tally of boots it did not. Written on each start,
    /// read onto STATUS as [`charter_proto::EnforcementGap`].
    boot_watch: BootWatch,
    /// The request/grant broker (None until paired with relays). Arc so the
    /// poll orchestrator drives it with the warden lock RELEASED.
    broker: Option<std::sync::Arc<AndroidBroker>>,
    /// The relay transports under [`Self::relay`] and [`Self::broker`], each
    /// with its own owed stretches in memory: the kept poll cursor is never
    /// later than the oldest second either still owes.
    owing: Vec<std::sync::Arc<dyn charter_sys::relay::RelayTransport + Send + Sync>>,
    /// Verified time-extensions the enactor deposits; the tick drains them
    /// into the ONE enforcing ledger (I13).
    inbox: ExtensionInbox,
    /// Durable queue of guardian-approved installs the install.apk enactor
    /// parks; Kotlin drains it each slow tick and reports outcomes (§2.4).
    installs: std::sync::Arc<crate::install::InstallQueue>,
    /// The break-glass override store (durable window + offline audit spool).
    break_glass: crate::breakglass::BreakGlass,
    /// When the CURRENT lock spell began, for the `listening` grace.
    ///
    /// In memory on purpose, unlike the stand-down grace which is persisted so a
    /// reboot cannot restart it. Here a reboot needs no defending against: it
    /// stops the audio, and the exemption requires audio to be actually playing,
    /// so there is nothing for a restarted clock to hand back.
    listening_lock_started: Option<u64>,
    /// Blocks on the broker's async surface (submit / poll).
    rt: std::sync::Arc<tokio::runtime::Runtime>,
    /// The local link to the guardian carrier on the home network, up while
    /// the broker is (it is rebuilt with it and stopped on unpair). Its sink
    /// is attached to both transports, so every machine→guardian wrap is
    /// offered to it before relay IO starts.
    link: Option<crate::link::LinkHandle>,
    /// Bumped each time a link is started, so an ingest that finishes after
    /// a rebuild or an unpair is never absorbed into the next pairing.
    link_gen: u64,
    /// How many wraps received over the link were `applied` (Kotlin posts an
    /// immediate enforcement tick when this moves). Memory only.
    link_applied_seq: u64,
    /// The lock this warden lives behind, for the link's ingest to reach
    /// back into: `&WARDEN` in production, a test's own in host tests.
    link_home: crate::link::WardenHome,
    /// Whether the link may dial a loopback guardian. Only host tests (a
    /// carrier on 127.0.0.1) turn it on; production keeps it `false`.
    link_allow_loopback: bool,
    /// Machine-wide clause mirror of the sole ward's clauses — what
    /// `time_extend_eod` reads for the today-only grant cap (the Linux
    /// single-ward layout).
    machine_clauses: RealClauseStore,
    mode: EnforceMode,

    /// The lock/warning edge machine over [`crate::times::assess`]'s verdict.
    enforcer: crate::times::EdgeMachine,
    /// Whether the interval just ended charged the budget and buckets: the
    /// verdict of the PRIOR tick, because the credit at the top of a tick is
    /// for the interval since the last one. `true` at start: a first tick
    /// after a restart charges (the strict direction).
    last_counts_against_budget: bool,
    /// The device's default browser package, reported by Kotlin each slow
    /// tick. An `onlyThese` time that lists sites implies it allowed; unknown
    /// adds nothing, so the sites are unreachable rather than the browser
    /// being guessed.
    default_browser: Option<String>,
    usage: Option<UsageLedger>,
    extension: Option<ExtensionLedger>,
    /// `usage` / `extension` is a fresh stand-in for one that would not read:
    /// never written to disk, and dropped at the next tick so the real one is
    /// read again.
    usage_stand_in: bool,
    extension_stand_in: bool,
    /// When this spell of an unreadable ledger began (the first tick that
    /// needed a stand-in).
    ledger_unreadable_since: Option<i64>,
    /// The stored ledgers have been checked against this pairing (see
    /// [`LedgerOwner`]) since init or the last release.
    ledger_bound: bool,
    /// The owner record would not read and was moved aside: the next bind
    /// cannot tell whose the stored ledgers are.
    ledger_owner_lost: bool,
    /// The day the usage of an unknown owner is kept to (see
    /// [`usage_provisional_path`]).
    usage_provisional_day: Option<String>,
    ledger_tz: String,
    ledger_week_start: WeekStart,
    last_tick_unix: Option<i64>,
    /// Latches true once a charter has been resolved for the ward, so a later
    /// unreadable tick still reports `configured=true` and the install-lockdown
    /// is preserved rather than torn down (I22). Persisted, so a restart keeps
    /// it; cleared only by a release.
    ever_configured: bool,
    /// Whether the latch has reached the disk; retried each tick until it has.
    ever_configured_saved: bool,
    /// Kotlin's report, each tick, that the platform denies this app usage
    /// access: the foreground cannot be read, so nothing would be metered.
    usage_access_off: bool,
    /// Packages with a visible activity besides the foreground one, as Kotlin
    /// last reported them: each limited group among them is charged too.
    visible_pkgs: Vec<String>,
    /// Apps a rule names that Kotlin reports it cannot suspend, for STATUS.
    unenforceable_apps: Vec<String>,
    /// The last tick that saw usage access off, while it stays off.
    usage_access_seen_at: Option<i64>,
    /// Usage-access off-time already spent today: `(ledger day, secs)`,
    /// capped at the grace and kept on disk, so switching access on for a
    /// tick neither restarts the grace nor does a restart.
    usage_access_spent: (String, i64),
    /// The last decision was the usage-access stand-in lock (no meter runs).
    usage_access_locked: bool,
    /// Clause kinds (store keys) the last tick found present but unreadable.
    unreadable_kinds: Vec<u16>,
    /// Denied asks the ward has already been told about, so the answer is
    /// announced ONCE however many ticks read the same terminal record.
    /// Seeded from the store on first use: a request denied before this
    /// process started has already had its moment (and still shows on the
    /// shade) — re-announcing it on every reboot would be nagging.
    announced_denials: Option<std::collections::HashSet<String>>,
    /// Where the screen-lock reset ledger lives (`<base>/screen-lock/`),
    /// outside everything a RELEASE clears.
    screen_lock_store: crate::screen_lock::LedgerStore,
    /// The screen-lock reset ledger (ring of outcomes + monotonic floor).
    /// `None` while the stored one will not READ: no reset is accepted then,
    /// and each one that arrives tries the read again.
    screen_lock: Option<crate::screen_lock::Ledger>,
    /// The accepted reset waiting for Kotlin (`charterTakeScreenLockReset`).
    /// Memory ONLY: it holds the PIN.
    screen_lock_pending: Option<crate::screen_lock::Pending>,
    /// The in-memory ledger holds a platform result that did not reach disk:
    /// each tick tries the write again, so a restart does not turn an
    /// `applied` back into `accepted`.
    screen_lock_dirty: bool,
    /// What the platform last said: a secure screen lock is set (STATUS
    /// `screenLockSecure`). `None` until Kotlin reports it.
    screen_lock_secure: Option<bool>,
    /// What the platform last said: the reset token is active (STATUS
    /// `screenLockResetReady`). `None` until Kotlin reports it.
    screen_lock_reset_ready: Option<bool>,
    /// What the platform last said: it will hold a reset token on this
    /// device at all (STATUS `screenLockResetSupported`). `false` once it has
    /// refused one outright. `None` until Kotlin reports it.
    screen_lock_reset_supported: Option<bool>,
}

/// Whether Free time's own (already hold-resolved) `apps` clause would let
/// `pkg` run: not in `blocked` under a blocklist, in `allowed` under an
/// allowlist, and not `hidden`. `None` (no clause) restricts nothing. A paused
/// clause lifts its posture lists (see [`Warden::app_policy`]) but never
/// `hidden`. Used to bound what an `onlyThese` time may IMPLY allowed: it
/// must not grant a browser Free time itself denies.
/// What is stored in the `apps` slot, as [`Warden::stored_apps_clause_state`]
/// reads it.
enum StoredApps {
    Absent,
    Usable(charter_proto::GrantApps),
    Unusable,
}

fn free_time_would_run(free: Option<charter_proto::GrantApps>, pkg: &str) -> bool {
    let Some(g) = free else {
        return true;
    };
    if g.hidden.iter().any(|h| h == pkg) {
        return false;
    }
    if g.is_paused() {
        return true;
    }
    match g.posture {
        charter_proto::AppPosture::Blocklist => !g.blocked.iter().any(|b| b == pkg),
        charter_proto::AppPosture::Allowlist => g.allowed.iter().any(|a| a == pkg),
    }
}

impl Warden {
    pub fn init(
        base_dir: &str,
        enforce_mode: &str,
        app_version_code: u64,
    ) -> Result<Warden, String> {
        let base = PathBuf::from(base_dir);
        std::fs::create_dir_all(&base).map_err(|e| format!("create base dir: {e}"))?;

        // M6: a machine key we cannot load (owned by another uid after a
        // restored backup or a manual push, an EIO) must NEVER stop the warden
        // existing. Failing init here used to leave Kotlin with no warden at
        // all: no tick, no lock, no accrual, the device frozen in whatever
        // state it was last left. Instead come up DEGRADED, as charterd does
        // (G3/B4): no identity, so no relay, no broker and no pairing — but
        // every clause already cached on disk goes on being enforced by the
        // tick, which reads the store directly. The load is retried on each
        // slow poll ([`Warden::retry_machine_key`]).
        let (signer, machine_sk, key_error) = load_machine_key(&base);
        let base_for_seq = base.clone();

        let pairing = RealPairingStore::with_base(&base);
        // F2: a pairing that will not READ must never come up as "unpaired".
        let ((guardian, subject, relays, paired_at), pairing_error) = match load_pairing(&pairing) {
            Ok(p) => (p, None),
            Err(e) => ((None, None, Vec::new(), 0), Some(e)),
        };
        let battery_settings = load_battery(&pairing);
        let pair_token = load_pair_token(&base);
        let boot_watch = load_boot_watch(&base).unwrap_or_default();
        let screen_lock_store = crate::screen_lock::LedgerStore::new(&base);
        let screen_lock = screen_lock_store.load().ok();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;

        let mut w = Warden {
            consumed: RealConsumedIdStore::with_base(&base),
            pending: RealPendingStore::with_base(&base),
            child_clauses: RealChildClauseStore::with_base(&base),
            curator_lists: RealCuratorListStore::with_base(&base),
            usage_store: RealUsageStore::with_base(&base),
            extension_store: RealExtensionStore::with_base(&base),
            usage_written: None,
            extension_written: None,
            pairing,
            signer,
            machine_clauses: RealClauseStore::with_base(&base),
            base,
            guardian,
            subject,
            relays,
            battery_settings,
            paired_at,
            machine_sk,
            key_error,
            pairing_error,
            relay: None,
            last_status: None,
            pair_token,
            boot_watch,
            broker: None,
            owing: Vec::new(),
            inbox: std::sync::Arc::new(Mutex::new(Vec::new())),
            installs: std::sync::Arc::new(crate::install::InstallQueue::new(Path::new(base_dir))),
            break_glass: crate::breakglass::BreakGlass::new(Path::new(base_dir)),
            listening_lock_started: None,
            installed_apps: Vec::new(),
            install_window: None,
            app_version_code,
            app_version_name: String::new(),
            debugging_open: None,
            debugging_memory: Mutex::new(DebuggingMemory::default()),
            consecutive_unreachable: 0,
            floor_refused: std::collections::BTreeSet::new(),
            last_ok_poll: load_poll_cursor(&base_for_seq),
            poll_window_logged: (false, 0),
            status_step_undelivered: None,
            status_seq: charter_spine::status_emit::StatusSeq::resume(
                load_status_seq(&base_for_seq),
                now_unix_ms(),
            ),
            rt: std::sync::Arc::new(rt),
            link: None,
            link_gen: 0,
            link_applied_seq: 0,
            link_home: &WARDEN,
            link_allow_loopback: false,
            mode: EnforceMode::parse(enforce_mode),
            enforcer: crate::times::EdgeMachine::new(),
            last_counts_against_budget: true,
            default_browser: None,
            usage: None,
            extension: None,
            usage_stand_in: false,
            extension_stand_in: false,
            ledger_unreadable_since: None,
            ledger_bound: false,
            ledger_owner_lost: false,
            usage_provisional_day: std::fs::read_to_string(usage_provisional_path(Path::new(
                base_dir,
            )))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
            ledger_tz: "UTC".into(),
            ledger_week_start: WeekStart::Mon,
            last_tick_unix: None,
            ever_configured: load_ever_configured(Path::new(base_dir)),
            ever_configured_saved: true,
            usage_access_off: false,
            visible_pkgs: Vec::new(),
            unenforceable_apps: Vec::new(),
            usage_access_seen_at: None,
            usage_access_spent: load_usage_access_spent(Path::new(base_dir)),
            usage_access_locked: false,
            unreadable_kinds: Vec::new(),
            announced_denials: None,
            screen_lock_store,
            screen_lock,
            screen_lock_pending: None,
            screen_lock_dirty: false,
            screen_lock_secure: None,
            screen_lock_reset_ready: None,
            screen_lock_reset_supported: None,
        };
        // An install from before the latch was kept on disk has none: latch it
        // now if a charter is stored, so a store that will not read on the
        // first tick does not read as "no charter".
        if let Some(subject) = w.subject {
            if let Ok(found) = w.child_clauses.clauses_for(&subject.to_hex()) {
                let stored: Vec<u16> = found
                    .clauses
                    .iter()
                    .map(|(k, _)| *k)
                    .chain(found.unreadable.iter().copied())
                    .collect();
                if any_enforceable(&stored) {
                    w.latch_configured();
                }
            }
        }
        w.rebuild_relay();
        Ok(w)
    }

    /// (Re)build the relay facade from the current pairing. Production builds
    /// (feature `real-relay`) get the real wss client; mock/test builds keep
    /// whatever the test injected via [`Warden::inject_relay`] — so this only
    /// replaces the facade when a real one can be built.
    fn rebuild_relay(&mut self) {
        #[cfg(feature = "real-relay")]
        {
            // The old link belongs to the old pairing and relay set.
            self.retire_link(std::time::Duration::ZERO, false);
            // What the old transports still owe goes with them: read again.
            let floor = self.owing.drain(..).filter_map(|r| r.owed_floor()).min();
            self.last_ok_poll = self.last_ok_poll.map(|t| floor.map_or(t, |f| f.min(t)));
            // No machine key (M6) means no identity to seal or sign with, so
            // no transport at all: the tick still enforces the cached clauses.
            if let (Some(g), false, Some(sk)) = (
                self.guardian,
                self.relays.is_empty(),
                self.machine_sk.as_deref().copied(),
            ) {
                // The link first: both transports take its sink.
                self.start_link();
                let sink = self.link.as_ref().map(|l| l.sink());
                // The wss client with compiled-in roots (no OS cert store).
                // Built here to keep a handle on what each transport still
                // owes (`owing`).
                let transport = || {
                    charter_sys::relay::RealRelayTransport::default().with_auth_signer(
                        std::sync::Arc::new(charter_sys::signer::RealMachineSigner::from_secret(
                            sk,
                        )),
                    )
                };
                let (reader, brokers) = (transport(), transport());
                self.owing = vec![
                    std::sync::Arc::new(reader.clone()),
                    std::sync::Arc::new(brokers.clone()),
                ];
                self.relay = crate::relay::BlockingRelay::new(reader, sk, g, self.relays.clone())
                    .map(|r| {
                        std::sync::Arc::new(r.with_outbox(&self.base).with_local_sink(sink))
                            as std::sync::Arc<dyn WardenRelay>
                    })
                    .ok();
                self.broker = self.build_broker(Box::new(brokers)).ok();
                // Nothing to ingest into without a broker.
                if self.broker.is_none() {
                    self.retire_link(std::time::Duration::ZERO, false);
                }
            } else {
                self.relay = None;
                self.broker = None;
            }
        }
    }

    /// Start a local link to the pinned guardian (state under the base dir).
    /// A link that will not start is logged and left off: relays carry on.
    #[cfg_attr(
        not(any(feature = "real-relay", feature = "mock", test)),
        allow(dead_code)
    )]
    fn start_link(&mut self) {
        self.retire_link(std::time::Duration::ZERO, false);
        let (Some(guardian), Some(sk)) = (self.guardian, self.machine_sk.as_deref().copied())
        else {
            return;
        };
        self.link_gen = LINK_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        match crate::link::LinkHandle::spawn(
            self.link_home,
            self.link_gen,
            sk,
            guardian,
            self.base.clone(),
            self.link_allow_loopback,
        ) {
            Ok(l) => self.link = Some(l),
            Err(e) => eprintln!("charter-link: not started: {e}"),
        }
    }

    /// Stop the local link, if one is running (never blocks). `forget` on
    /// unpair: its outbox and remembered address go too.
    fn retire_link(&mut self, grace: std::time::Duration, forget: bool) {
        if let Some(l) = self.link.take() {
            l.retire(grace, forget);
        }
    }

    /// The broker that serves link generation `gen`, if that link is still
    /// the live one.
    pub(crate) fn link_broker(&self, gen: u64) -> Option<std::sync::Arc<AndroidBroker>> {
        match &self.link {
            Some(l) if l.gen() == gen => self.broker.clone(),
            _ => None,
        }
    }

    /// Finish a wrap the broker ingested from link generation `gen`, under
    /// the warden lock, and say what to ACK. A RELEASE goes through
    /// [`Warden::try_apply_releases`] — the same verification and epoch floor
    /// as a polled one — and a SCREEN_LOCK_RESET through
    /// [`Warden::absorb_screen_lock_reset`], as a polled one does, so its ACK
    /// says what the device did with it (never `ignored`). After any
    /// `applied` clause the ward's clauses are mirrored for the broker's EOD
    /// cap, as the poll path does.
    pub(crate) fn absorb_local(
        &mut self,
        gen: u64,
        out: charter_spine::LocalIngestOutcome,
        now: u64,
    ) -> charter_link::AckResult {
        use charter_link::AckResult;
        let live = matches!(&self.link, Some(l) if l.gen() == gen);
        let mut result = out.result;
        if let Some(release) = out.release {
            result = if !live {
                AckResult::Failed
            } else {
                let (applied, detail) = self.try_apply_releases(&[release], now);
                eprintln!("charter-link: {detail}");
                if applied {
                    AckResult::Applied
                } else {
                    AckResult::Refused
                }
            };
        }
        if let Some((event, _seal_author)) = out.screen_lock_reset {
            result = if !live {
                AckResult::Failed
            } else {
                self.absorb_screen_lock_reset(&event, now)
            };
        }
        if result == AckResult::Applied {
            if out.inner_kind == Some(CHARTER_DEVICE_CLAUSE) {
                self.mirror_ward_clauses();
                self.check_self_update(now);
            }
            self.link_applied_seq += 1;
        }
        result
    }

    /// Kotlin's discovery result: the full current set of guardian carrier
    /// addresses and the network they were found on
    /// (`{"addrs":["192.168.1.5:47615"],"netHandle":…}`).
    pub fn link_discovered(&self, addrs_json: &str) -> Result<(), String> {
        let found = crate::link::parse_discovered(addrs_json)?;
        if let Some(l) = &self.link {
            l.set_discovered(found);
        }
        Ok(())
    }

    /// A network change, screen-on or liveness alarm: retry the link now
    /// (tokio timers do not run while the phone is in deep sleep).
    pub fn link_kick(&self) {
        if let Some(l) = &self.link {
            l.kick();
        }
    }

    /// The `charterLinkState` body.
    pub fn link_state_json(&self) -> String {
        crate::link::state_json(
            self.link.as_ref().map(|l| (l.snapshot(), l.gen())),
            self.link_applied_seq,
        )
    }

    /// Stand up the spine broker over `relay` (M9 crash-reconcile runs inside
    /// `Broker::new`). The time.extend enactor validates against the signed
    /// grant (u16/1440, today-only EOD in clause tz) and deposits into the
    /// inbox the tick drains — exactly the Linux seam (I13).
    fn build_broker(
        &self,
        relay: Box<dyn charter_sys::relay::RelayTransport + Send + Sync>,
    ) -> Result<std::sync::Arc<AndroidBroker>, String> {
        let guardian = self.guardian.ok_or("not paired")?;
        let subject = self.subject.ok_or("no sole ward")?;
        let machine_sk = self
            .machine_sk
            .as_deref()
            .copied()
            .ok_or("machine key unavailable")?;
        let sys = AndroidSystem::with_base(&self.base).map_err(|e| format!("system: {e:?}"))?;
        let facade = AndroidTransportFacade::new(relay, machine_sk, guardian, self.relays.clone())?
            .with_outbox(&self.base)
            .with_local_sink(self.link.as_ref().map(|l| l.sink()));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut registry = EnactorRegistry::new();
        registry.register(Box::new(
            TimeExtendEnactor::new(std::sync::Arc::new(Mutex::new(
                SpineEnforcerRuntime::fresh(&self.ledger_tz, now),
            )))
            .with_inbox(self.inbox.clone()),
        ));
        registry.register(Box::new(crate::install::InstallApkEnactor::new(
            self.installs.clone(),
        )));
        // app.open enacts nothing (the apps clause carries the hold) —
        // registered so an allowed ask reaches `Enacted` instead of stalling
        // as `Failed` with no enactor at all (see `AppOpenEnactor`'s doc).
        registry.register(Box::new(AppOpenEnactor));
        Ok(std::sync::Arc::new(Broker::new(
            sys,
            facade,
            OsEntropy,
            registry,
            Box::new(NullEventSink),
            subject,
        )))
    }

    /// Verify each polled RELEASE against the pinned guardian + this machine;
    /// apply the first that authenticates AND postdates the CURRENT pairing
    /// epoch. Returns true iff released.
    ///
    /// `verify_release`'s own freshness bound (48h) alone is not enough: it
    /// stops a WEEK-old replay, but a release from an EARLIER pairing to the
    /// SAME guardian — e.g. "disconnect" followed minutes later by "set up
    /// again" — re-authenticates cleanly (same signer, same machine, still
    /// fresh) and would otherwise re-unpair a device the guardian just
    /// re-paired. `self.paired_at` (from the pinned `Pairing.paired_at`,
    /// stamped at `pair()` time) is the monotonic floor: a release dated
    /// before it predates the guardian's later decision to re-pair, so it's
    /// stale relative to THIS pairing even though it's a genuine, fresh-
    /// enough, correctly-signed event. Caught live 2026-07-22 — Robin's Pixel
    /// re-paired repeatedly and was immediately un-paired again by its own
    /// prior release, redelivered every poll for the rest of the 48h window.
    /// Returns `(applied, diagnostic)` — `diagnostic` is surfaced in the
    /// poll's `reason` (Kotlin logs every `PollResult`) so a live device's
    /// release handling is observable without a debugger: how many
    /// candidates arrived and why each one was or wasn't honored (#49
    /// sibling investigation, 2026-07-22).
    fn try_apply_releases(
        &mut self,
        releases: &[(charter_primitives::NostrEvent, PubKey)],
        now: u64,
    ) -> (bool, String) {
        let Some(guardian) = self.guardian else {
            return (false, "release(s) seen but already unpaired".into());
        };
        let machine = self.signer.pubkey();
        let mut detail = format!(
            "release check: {} candidate(s), paired_at={}",
            releases.len(),
            self.paired_at
        );
        for (event, _seal_author) in releases {
            if let Err(e) = charter_verify::verify_release(event, &guardian, &machine, now) {
                detail.push_str(&format!(" | verify_release failed: {e:?}"));
                continue;
            }
            let payload = match charter_proto::ReleasePayload::from_json(&event.content) {
                Ok(p) => p,
                Err(e) => {
                    detail.push_str(&format!(" | payload parse failed: {e:?}"));
                    continue;
                }
            };
            if payload.issued_at < self.paired_at {
                detail.push_str(&format!(
                    " | REJECTED stale: issued_at={} < paired_at={}",
                    payload.issued_at, self.paired_at
                ));
                continue;
            }
            self.apply_release(now);
            return (
                true,
                format!("{detail} | APPLIED: issued_at={}", payload.issued_at),
            );
        }
        (false, detail)
    }

    /// A guardian is releasing this phone: make ONE best-effort publish of
    /// every audit still held (break-glass, screen-lock outcomes, emergency
    /// calls) to the releasing guardian, then clear the spool. A held wrap is
    /// published as it is; one with none, or one that has waited over a day, is
    /// built afresh for the pairing that is still in place. A relay that does
    /// not take it, or a phone with no relay at all, loses it: the alternative
    /// is a press made under this guardian reaching the next one.
    ///
    /// This NEVER waits for the network, because the warden lock is held here
    /// and every other user of it (the emergency report, break-glass, the
    /// enforcement tick, the link's ingests) would wait too. The wraps are
    /// built here (local crypto), each is offered to the local link, so the
    /// retire grace that follows can carry it over the LAN when the relays are
    /// down, and the publish then runs on a detached thread of its own (a
    /// release can arrive on a thread that belongs to the link's async
    /// runtime, where the relay's blocking publish must not be started). The
    /// spool is cleared at once; the thread owns the wraps and the relay.
    ///
    /// A spool that cannot be read now is set aside (removed if it cannot be
    /// moved), not left for a later round to read and send to the next
    /// guardian; and an audit stamped for another guardian is not sent to this
    /// one.
    fn flush_audits_on_release(&self, now: u64) {
        // An unreadable spool is set aside here (never left in place for a
        // later round to read and send to the next guardian), and an entry
        // stamped for another guardian is not sent to this one.
        let held = self
            .break_glass
            .take_for_release(self.guardian_hex().as_deref());
        if held.is_empty() {
            return;
        }
        match self.relay.clone() {
            Some(relay) => {
                let mut wraps = Vec::with_capacity(held.len());
                for e in held {
                    let wrap = match e.wrap {
                        Some(w)
                            if now.abs_diff(w.created_at)
                                <= crate::breakglass::REBUILD_AFTER_SECS =>
                        {
                            Some(w)
                        }
                        _ => relay.build_audit_wrap(e.tags, now),
                    };
                    match wrap {
                        Some(w) => {
                            // The link drops a wrap it already holds (same
                            // id), so a wrap offered when it was journaled is
                            // not duplicated.
                            relay.offer_audit_local(&w);
                            wraps.push(w);
                        }
                        None => eprintln!(
                            "charter: a held audit could not be built for the releasing guardian"
                        ),
                    }
                }
                let spawned = std::thread::Builder::new()
                    .name("charter-release-audits".into())
                    .spawn(move || {
                        for w in wraps {
                            if relay.publish_wrap(w).is_err() {
                                eprintln!("charter: a held audit could not be sent to the releasing guardian");
                            }
                        }
                    });
                if spawned.is_err() {
                    eprintln!("charter: held audits could not be sent on release");
                }
            }
            None => eprintln!("charter: no relay: held audits are dropped on release"),
        }
        if !self.break_glass.clear_audits() {
            eprintln!("charter: the audit spool could not be cleared on release");
        }
    }

    /// Apply a guardian-signed RELEASE: the parent-gated unpair. Drops the
    /// pairing, forgets every clause, resets enforcement, and clears the
    /// pin-once — the device returns to "waiting to pair" and can be re-paired,
    /// including to a DIFFERENT guardian. The next tick emits the inert +
    /// unlocked decision, so Kotlin lifts all restrictions. Caller has already
    /// authenticated the event via `verify_release`.
    fn apply_release(&mut self, now: u64) {
        // The broker first, before anything is wiped: a relay round or a
        // local-link ingest may be inside one of its handlers right now (the
        // link runs beside the poll thread). `mark_released` waits for that
        // handler to finish and makes every later one refuse, so nothing it
        // stores can land in the directories cleared below.
        if let Some(b) = &self.broker {
            b.mark_released();
        }
        // Whatever the ward pressed that this guardian has not yet been told
        // goes to THIS guardian, once, before the pairing is wiped; the spool
        // is then cleared, so it can never be sent to the next guardian.
        self.flush_audits_on_release(now);
        // Every clause goes, but the gift record keeps its ids, each retired
        // until it expires, so a release and re-pair cannot apply a gift
        // twice; if the gifts cannot be sealed, everything goes.
        if let Err(e) = charter_spine::gifts::release_clear(&self.child_clauses, now) {
            eprintln!("charter: the clause store could not be cleared on release ({e:?})");
        }
        // The machine-wide store too: it holds the web (`content`) clause the
        // broker stored and the ward clauses mirrored for the broker. Left in
        // place, a released phone re-paired to anyone would keep enforcing the
        // previous guardian's web rules.
        let _ = std::fs::remove_dir_all(self.base.join("clauses"));
        let _ = self.pairing.clear();
        self.guardian = None;
        self.subject = None;
        self.relays.clear();
        self.battery_settings = None;
        self.paired_at = 0;
        self.pair_token = None;
        // The next pairing reads its inbox from the full lookback.
        self.last_ok_poll = None;
        self.floor_refused.clear();
        let _ = std::fs::remove_file(poll_cursor_path(&self.base));
        self.relay = None;
        self.broker = None;
        self.owing.clear();
        // A short grace so the ACK for a release that arrived over the link
        // still goes out; the link then stops (nothing is paired any more).
        self.retire_link(std::time::Duration::from_millis(1500), true);
        self.last_status = None;
        self.enforcer = crate::times::EdgeMachine::new();
        self.last_counts_against_budget = true;
        self.usage = None;
        self.extension = None;
        self.usage_stand_in = false;
        self.extension_stand_in = false;
        self.ledger_unreadable_since = None;
        // The ledgers on disk go with the pairing: the next family starts
        // from nothing. The owner record goes last, and only once they are
        // gone, so a ledger that would not delete is still refused later.
        let mut gone = true;
        if let Ok(dir) = std::fs::read_dir(&self.base) {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let ledger = ["usage.json", "extension.json"]
                    .iter()
                    .any(|f| name == *f || name.starts_with(&format!("{f}.")));
                if ledger {
                    if let Err(e) = std::fs::remove_file(entry.path()) {
                        eprintln!(
                            "charter: could not clear {name} on release ({:?})",
                            e.kind()
                        );
                        gone = false;
                    }
                }
            }
        }
        if gone {
            let _ = std::fs::remove_file(ledger_owner_path(&self.base));
        }
        let _ = std::fs::remove_file(usage_provisional_path(&self.base));
        self.usage_provisional_day = None;
        self.ledger_owner_lost = false;
        self.usage_written = None;
        self.extension_written = None;
        self.ledger_bound = false;
        self.last_tick_unix = None;
        self.ever_configured = false;
        self.ever_configured_saved = true;
        if let Err(e) = std::fs::remove_file(ever_configured_path(&self.base)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "charter: could not clear the configured latch ({:?})",
                    e.kind()
                );
            }
        }
        if let Ok(mut v) = self.inbox.lock() {
            v.clear();
        }
        // A reset not yet taken goes with the guardian's authority. The
        // screen-lock ledger does NOT: it lives outside everything cleared
        // above, so its floor still voids a replay after a re-pairing, and the
        // outcomes it records are never erased by a release (the ward's own
        // notice history is Kotlin's, also outside the cleared stores).
        self.screen_lock_pending = None;
        // Installs approved under this guardian go with their authority.
        self.installs.clear();
    }

    /// Every guardian-approved install currently parked, oldest-first — Kotlin
    /// drains this each slow tick, performs each install (verifying signing
    /// continuity against `signerCertSha256` BEFORE committing), and reports
    /// each outcome back via [`Warden::install_result`].
    /// Each is counted as an attempt here, before Kotlin starts it, so one
    /// that never returns (a process killed mid-download) still shows.
    pub fn drain_installs(&self, now: u64) -> Vec<crate::install::PendingInstall> {
        let due: Vec<_> = self
            .installs
            .list(now)
            .into_iter()
            .filter(|i| i.due(now))
            .collect();
        for item in &due {
            let mut counted = item.clone();
            counted.attempts = counted.attempts.saturating_add(1);
            self.installs.update(&counted);
        }
        due
    }

    /// Record the outcome of an install Kotlin attempted. `ok`/`terminal` clear
    /// the directive (success, or a permanent failure not worth retrying — a
    /// signing-continuity mismatch, a corrupt archive); anything else leaves it
    /// queued for the next tick (a transient failure — the enactors are
    /// idempotent, so a retry of an already-present version is a no-op success).
    pub fn install_result(&self, req_id: &str, status: &str, reason: &str) {
        let Some(mut item) = self.installs.get(req_id) else {
            return;
        };
        if status == "ok" || (status == "terminal" && item.source != "url") {
            self.installs.remove(req_id);
            return;
        }
        // Transient: it stays queued and retries — but RECORD that it failed,
        // and why. A directive retrying forever in silence is what let a phone
        // sit two days behind while the guardian saw nothing but an Update
        // button that kept coming back (2026-07-24..26). The attempt itself
        // was counted when it was drained.
        item.last_error = (!reason.is_empty()).then(|| {
            // Bounded: this goes out on STATUS.
            reason.chars().take(120).collect::<String>()
        });
        if status == "terminal" {
            // A url update the platform refused for good stays, marked, so
            // the standing clause does not park it afresh and download it
            // again every round; it is tried again after a long back-off.
            item.terminal = true;
            item.retry_at = Some(now_unix_ms() / 1000 + TERMINAL_RETRY_SECS);
        }
        self.installs.update(&item);
    }

    /// Has a guardian said no since we last looked? True at most once per
    /// denied request.
    ///
    /// The ward asked and then went about their day; the answer has to find
    /// them, not wait on the lock screen for them to come back — an answer
    /// nobody sees is indistinguishable from being ignored, which is the one
    /// thing a companion tool must never do.
    ///
    /// First call SEEDS instead of announcing: everything already terminal when
    /// this process started has had its moment (and still reads on the shade),
    /// so a reboot never replays old refusals.
    fn take_fresh_denial(&mut self) -> bool {
        let denied: Vec<String> = self
            .list_requests(32)
            .into_iter()
            .filter(|r| r.state == charter_spine::lifecycle::RequestState::Denied)
            .map(|r| r.req_id.to_hex())
            .collect();
        match self.announced_denials.as_mut() {
            None => {
                self.announced_denials = Some(denied.into_iter().collect());
                false
            }
            Some(seen) => {
                let mut fresh = false;
                for id in denied {
                    if seen.insert(id) {
                        fresh = true;
                    }
                }
                fresh
            }
        }
    }

    /// The guardian's unasked-for gifts of time that are live right now,
    /// oldest first: each pending gift filed by id (two in one poll are both
    /// here) and the one in the clause slot, less those already retired.
    /// Fail-CLOSED on anything malformed or expired, like every clause that
    /// loosens enforcement. `group_id` is the gift's `groupId` verbatim —
    /// routing it against the ward's CURRENT `buckets` clause (existence can
    /// change between the gift's authoring and this tick) is the caller's
    /// job, exactly as charterd's `gift_route` does.
    ///
    /// The ledger id is namespaced so it can never collide with a reqId hex
    /// in the ledger's applied-list — the two share one pool by design (a
    /// gift and a granted ask are the same thing to the enforcer), but they
    /// must never be mistaken for each other.
    pub fn gifts_now(&self, now: u64) -> Vec<GiftNow> {
        let Some(subject) = self.subject else {
            return Vec::new();
        };
        charter_spine::gifts::live_gifts(&self.child_clauses, &subject.to_hex(), now)
            .into_iter()
            .filter_map(|body| {
                let minutes = body.minutes_now(now)?;
                Some(GiftNow {
                    id: format!("gift:{}", body.id),
                    gift_id: body.id,
                    minutes,
                    group_id: body.group_id,
                    time: body.time,
                })
            })
            .collect()
    }

    /// The guardian's standing stand-down as enforcement needs it, or `None`.
    ///
    /// Fails OPEN, unlike [`Warden::gift_now`]: a stand-down TIGHTENS
    /// enforcement, so any doubt must resolve to "no lock". A malformed clause
    /// that locks a ward out of her own phone while her guardian believes she is
    /// fine is the worse failure, and he can see it did not apply and try again.
    pub fn stand_down_now(&self, now: u64) -> Option<charter_schedule::enforcer::StandDown> {
        let subject = self.subject?;
        let hex = subject.to_hex();
        // The grace rule (first-sight pinning, the monotonic-floor nudge) is
        // SHARED — spec/contract.md promises it lives in one place, because a
        // second copy is exactly where a lock-that-never-lands drifts in.
        charter_spine::standdown::stand_down_now(
            &charter_spine::standdown::ChildSlot {
                store: &self.child_clauses,
                subject_hex: &hex,
            },
            now,
        )
    }

    /// Is a guardian-signed maintenance window open right now? Fail-CLOSED:
    /// no clause, malformed, expired or absurdly long ⇒ shut, and the install
    /// lock stays on. This is the one clause that loosens enforcement, so
    /// every uncertainty resolves to "locked".
    pub fn maintenance_open(&self, now: u64) -> bool {
        self.maintenance_body()
            .map(|b| b.is_open(now))
            .unwrap_or(false)
    }

    /// The stored maintenance clause body, if any. Split out because the ward's
    /// own notice needs the window's REAL expiry: it was showing the core's
    /// one-hour ceiling for every window, so a 30-minute one told the child they
    /// had 60 (caught on Robin's phone, 2026-07-30). A ward being told they
    /// have longer than they do is the one direction this must never round.
    fn maintenance_body(&self) -> Option<charter_proto::MaintenanceBody> {
        let subject = self.subject?;
        let stored = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Maintenance.store_key(),
            )
            .ok()
            .flatten()?;
        // A version this build does not implement is no window at all — the
        // same answer `MaintenanceBody::is_open` gives, so the notice can
        // never quote an expiry from a body the lock itself ignored.
        serde_json::from_str::<charter_proto::MaintenanceBody>(&stored)
            .ok()
            .filter(|b| b.v == charter_proto::CLAUSE_VERSION)
    }

    /// What the guardian needs to see about a stuck update: the oldest install
    /// directive that has failed at least once, as JSON, or "" when everything
    /// is healthy. Deliberately reports the DIRECTIVE, not the app inventory —
    /// per-app detail is not the guardian's business (see the per-device memo).
    pub fn install_health(&self, now: u64) -> String {
        // An attempt is counted as it starts, so the first one in flight is
        // not yet news; a failure, or a second attempt, is.
        let worst = self
            .installs
            .list(now)
            .into_iter()
            .filter(|i| i.attempts > 1 || i.last_error.is_some() || i.terminal)
            .min_by_key(|i| i.at);
        match worst {
            None => String::new(),
            Some(i) => {
                let mut v = serde_json::json!({
                    "packageName": i.package_name,
                    "versionCode": i.version_code,
                    "attempts": i.attempts,
                    "sinceUnix": i.at,
                    "lastError": i.last_error,
                });
                if i.terminal {
                    v["terminal"] = serde_json::Value::Bool(true);
                    v["retryAtUnix"] = serde_json::json!(i.retry_at);
                }
                v.to_string()
            }
        }
    }

    /// The sole ward's stored `buckets` clause, if there is a parseable,
    /// structurally valid one — mirrors charterd's `parse_buckets`. Fail-safe
    /// by design: `None` on absent/unparseable JSON or a body that fails its
    /// own invariants (`is_valid`, e.g. a duplicate bucket id) — a cap that
    /// cannot be trusted must never confiscate an app the ward is entitled to.
    ///
    /// Pause is deliberately NOT filtered here: STATUS still reports a paused
    /// set's raw meters (so the family sees what was spent even while the
    /// cap is lifted). [`charter_schedule::bucket_for_app`] and
    /// [`charter_schedule::spent_bucket_apps`] already fail-safe on pause
    /// internally (credit/suspend nothing), so every caller shares one rule.
    fn buckets_clause(&self) -> Option<charter_schedule::GrantBuckets> {
        self.buckets_clause_checked().ok().flatten()
    }

    /// [`Warden::buckets_clause`], keeping a store READ failure distinct from
    /// "no usable clause". The enforcement path must never mistake the one
    /// for the other: an unreadable clause is not an absent one (F1).
    fn buckets_clause_checked(&self) -> Result<Option<charter_schedule::GrantBuckets>, String> {
        self.require_readable_pairing()?;
        let Some(subject) = self.subject else {
            return Ok(None);
        };
        let Some(stored) = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Buckets.store_key(),
            )
            .map_err(|e| format!("buckets clause unreadable: {e:?}"))?
        else {
            return Ok(None);
        };
        let Ok(body) = serde_json::from_str::<charter_schedule::GrantBuckets>(&stored) else {
            return Ok(None);
        };
        Ok(body.is_valid().then_some(body))
    }

    /// The sole ward's per-bucket ("named time") suspensions at `now_unix`:
    /// the packages whose bucket has spent EITHER axis (day or week) right
    /// now — extra-adjusted by any granted `time.extend`/gift to that
    /// bucket's own pool, mirroring the Linux ward's spent-bucket sweep
    /// (charterd `runtime.rs`, the `blocked.extend(spent)` block) and this
    /// module's own [`Warden::app_rule_suspensions`] shape. Spending a bucket
    /// closes THAT bucket's apps only — never the whole device. Fail-safe: no
    /// ward / no clause / malformed / paused / no ledgers yet ⇒ empty (suspend
    /// nothing — an unreadable cap must never confiscate an app the ward is
    /// entitled to).
    ///
    /// A store READ failure is the exception: it is `Err`, never "empty", so
    /// Kotlin keeps the suspensions it last applied rather than lifting them
    /// for the tick (F1).
    ///
    /// Same shape as charterd's twin, so the same dependency holds here: this
    /// subtracts `extra` from spent before comparing to the RAW cap, while
    /// the ward's own view adds `extra` onto the DISPLAYED cap instead —
    /// algebraically the same inequality, agreeing only because the
    /// `saturating_sub` floor at 0 never bites, which itself only holds
    /// because `GrantBuckets::is_valid` rejects a 0-minute cap. See
    /// `runtime.rs`'s identical sweep for the worked-through reasoning.
    pub fn bucket_suspensions(&self, now_unix: i64) -> Result<Vec<String>, String> {
        let Some(body) = self.buckets_clause_checked()? else {
            return Ok(Vec::new());
        };
        let Some(usage) = self.usage.as_ref() else {
            return Ok(Vec::new());
        };
        let extension = self.extension.as_ref();
        Ok(charter_schedule::spent_bucket_apps(&body, |id| {
            let extra = extension
                .map(|e| e.bucket_extra_secs(now_unix, id))
                .unwrap_or(0);
            charter_schedule::BucketSpent {
                day_secs: usage
                    .app_bucket_today_secs(now_unix, id)
                    .saturating_sub(extra),
                week_secs: usage
                    .app_bucket_week_secs(now_unix, id)
                    .saturating_sub(extra),
            }
        }))
    }

    /// The `askFirst` apps still gated right now, labelled from the device's
    /// own inventory where possible — the ward's "Ask to open" list. Mirrors
    /// charterd's `ask_first_apps_from_apps` pkg-for-pkg (same clause, same
    /// fail-safe rules — [`Warden::apps_clause`] has already dropped an
    /// absent/malformed/paused clause).
    ///
    /// "Gated" is POSTURE-aware, same as charterd's twin: under `blocklist` a
    /// pkg is offered when it is BOTH named in `askFirst` AND still actually
    /// in `blocked` right now (after holds resolve). Under `allowlist`,
    /// `blocked` is never populated by the clause itself (it is DERIVED —
    /// everything not in `allowed`), so checking it here would always read
    /// empty and the ask affordance would be permanently dead (found in
    /// review) — a pkg is offered instead whenever it is NOT in `allowed`.
    fn ask_first_now(&self, now_unix: i64) -> Vec<(String, String)> {
        // §Times: the composed clause, so an `onlyThese` time (which clears
        // the ask-first hints) offers none and an `everythingExcept` time
        // offers only those still blocked.
        let Some(effective) = self
            .composed_apps(now_unix)
            .ok()
            .and_then(|(c, _)| c)
            .filter(|g| !g.is_paused())
        else {
            return Vec::new();
        };
        if effective.ask_first.is_empty() {
            return Vec::new();
        }
        let g = &effective;
        let gated = |pkg: &str| -> bool {
            match effective.posture {
                charter_proto::AppPosture::Blocklist => effective.blocked.iter().any(|b| b == pkg),
                charter_proto::AppPosture::Allowlist => !effective.allowed.iter().any(|a| a == pkg),
            }
        };
        g.ask_first
            .iter()
            .filter(|pkg| gated(pkg))
            .map(|pkg| {
                let label = self
                    .installed_apps
                    .iter()
                    .find(|a| &a.pkg == pkg)
                    .map(|a| a.label.clone())
                    .unwrap_or_else(|| pkg.clone());
                (pkg.clone(), label)
            })
            .collect()
    }

    /// The named-times mirror for the ward's own surface (spec D-Bus parity,
    /// Task 9 UI): every bucket's day/week picture — same field shape as
    /// Linux's `BucketView` (`charter-ipc::dto`) — plus the `askFirst` list
    /// with labels, so Task 9's Kotlin UI needs no policy read of its own.
    /// `""` bucket meters when the ledgers aren't loaded yet (before the
    /// first tick): `used_seconds: 0`, walls reported as configured.
    pub fn bucket_views_json(&self, now_unix: i64) -> String {
        let buckets = self.buckets_clause();
        let groups: Vec<dto::BucketView> = match &buckets {
            Some(body) => {
                let usage = self.usage.as_ref();
                let extension = self.extension.as_ref();
                body.buckets
                    .iter()
                    .map(|b| {
                        let day_used = usage
                            .map(|u| u.app_bucket_today_secs(now_unix, &b.id))
                            .unwrap_or(0);
                        let week_used = usage
                            .map(|u| u.app_bucket_week_secs(now_unix, &b.id))
                            .unwrap_or(0);
                        // M-4: `spent` stays RAW here — `bucket_view` adds
                        // `extra` onto the CAP instead of subtracting it from
                        // spent, so the ward's remaining counts down honestly
                        // through a granted surplus instead of freezing at
                        // the base cap (see `bucket_view`'s doc comment).
                        let extra = extension
                            .map(|e| e.bucket_extra_secs(now_unix, &b.id))
                            .unwrap_or(0);
                        let spent = charter_schedule::BucketSpent {
                            day_secs: day_used,
                            week_secs: week_used,
                        };
                        bucket_view(b, body.is_paused(), day_used, spent, extra)
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        let ask_first: Vec<dto::AskFirstAppView> = self
            .ask_first_now(now_unix)
            .into_iter()
            .map(|(pkg, label)| dto::AskFirstAppView { pkg, label })
            .collect();
        serde_json::to_string(&dto::BucketViewsPayload {
            buckets: groups,
            ask_first,
        })
        .unwrap_or_default()
    }

    /// The sole ward's stored `apps` clause at this build's version, paused or
    /// not. Only [`Warden::app_policy`] wants the paused one (for `hidden`,
    /// which `paused` does not lift); everything else reads [`Warden::apps_clause`].
    fn stored_apps_clause(&self) -> Option<charter_proto::GrantApps> {
        self.stored_apps_clause_checked().ok().flatten()
    }

    /// [`Warden::stored_apps_clause`], keeping a store READ failure distinct
    /// from "no usable clause". Only the enforcement path
    /// ([`Warden::app_policy`]) needs the difference: there an unreadable
    /// clause read as "none" unsuspended and unhid every app for a tick (F1).
    fn stored_apps_clause_checked(&self) -> Result<Option<charter_proto::GrantApps>, String> {
        Ok(match self.stored_apps_clause_state()? {
            StoredApps::Usable(g) => Some(g),
            StoredApps::Absent | StoredApps::Unusable => None,
        })
    }

    /// [`Warden::stored_apps_clause_checked`], keeping "nothing stored" apart
    /// from "stored but unusable" (unparseable, or a version this build does
    /// not understand). Enforcement treats both as no lists, but anything that
    /// LOOSENS on the strength of Free time's lists (an `onlyThese` time
    /// implying a browser or an always-available app) must treat an unusable
    /// clause as unknown, not as permissive.
    fn stored_apps_clause_state(&self) -> Result<StoredApps, String> {
        self.require_readable_pairing()?;
        let Some(subject) = self.subject else {
            return Ok(StoredApps::Absent);
        };
        let Some(stored) = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Apps.store_key(),
            )
            .map_err(|e| format!("apps clause unreadable: {e:?}"))?
        else {
            return Ok(StoredApps::Absent);
        };
        Ok(
            match serde_json::from_str::<charter_proto::GrantApps>(&stored) {
                // A future clause version this build does not understand is
                // treated exactly like a malformed body — matches Linux's
                // `blocked_pkgs_from_apps`/`ask_first_apps_from_apps`
                // (`apps_policy.rs`), so a version bump behaves identically on
                // both platforms: the loosening direction (a blocked-list simply
                // stops being enforced) rather than confiscating on a guess.
                Ok(g) if g.v == charter_proto::APPS_VERSION => StoredApps::Usable(g),
                _ => StoredApps::Unusable,
            },
        )
    }

    /// Whether Free time's own `apps` clause would let `pkg` run at `now`, for
    /// the places a named time IMPLIES an app allowed. No clause restricts
    /// nothing; a stored clause that cannot be used is unknown, so nothing is
    /// implied (closed).
    fn free_time_runs(&self, now: i64, pkg: &str) -> Result<bool, String> {
        Ok(match self.stored_apps_clause_state()? {
            StoredApps::Absent => true,
            StoredApps::Usable(g) => {
                free_time_would_run(Some(g.effective_at(now.max(0) as u64)), pkg)
            }
            StoredApps::Unusable => false,
        })
    }

    /// The sole ward's stored `apps` clause, if there is a usable one.
    fn apps_clause(&self) -> Option<charter_proto::GrantApps> {
        // Fail-closed: a malformed, future-versioned, or paused clause
        // suspends nothing.
        self.stored_apps_clause().filter(|g| !g.is_paused())
    }

    /// The sole ward's standing per-app policy AS ENFORCED AT `now_unix`
    /// (`GrantApps` JSON), or "" when there is none / it's paused / not paired /
    /// malformed (fail-closed: no per-app suspension). Kotlin parses it and
    /// suspends the resulting package set level-triggered, INDEPENDENT of the
    /// time lock — a blocked app stays blocked even during allowed screen time
    /// (the D3 per-app dimension).
    ///
    /// Any live time-boxed HOLD is folded into the lists here, so Kotlin never
    /// has to know holds exist: it reads posture + lists exactly as it always
    /// did. Recomputed per call for the same reason [`Warden::tethering_mode`]
    /// is — a hold ends at an absolute instant, and a stored clause re-read
    /// after a reboot must not extend it by a second.
    ///
    /// `hidden` ("remove from device") is the one field `paused` does NOT
    /// lift: pausing app blocks for an hour must not make a tablet's OEM
    /// bloatware reappear. A paused clause that names hidden apps is still
    /// surfaced — with its posture lists EMPTIED, so Kotlin's suspend set
    /// (which reads posture + lists and knows nothing of `paused`) blocks
    /// nothing, while its hide reconcile still sees the list. A paused
    /// clause hiding nothing stays "" exactly as before (2026-08-27).
    ///
    /// `Err` when the stored clause cannot be READ (F1). That is not "no
    /// policy": Kotlin keeps the suspended and hidden sets it last applied
    /// until a read succeeds, rather than lifting every block for the tick.
    pub fn app_policy(&self, now_unix: i64) -> Result<String, String> {
        // §Times: composed over the active named time (Free time's own clause,
        // unchanged, when none is running).
        let (composed, named) = self.composed_apps(now_unix)?;
        let Some(mut eff) = composed else {
            return Ok(String::new());
        };
        // An `onlyThese` time that lists sites implies the device's sanctioned
        // web runtime allowed, or its sites could never be opened. Android's
        // is the default browser package; if Kotlin has not reported one,
        // nothing is added and the sites are unreachable rather than a
        // browser being guessed (the closed direction).
        //
        // The implication reaches only a browser Free time would itself run:
        // `compose_apps` has already cleared Free's `blocked` list, so adding
        // the default browser blindly would turn a browser the guardian
        // blocked (one with a built-in proxy, say) into a runnable one the
        // moment the ward set it as default. Free blocking it, not listing it
        // under an allowlist, or hiding it means no browser at all in this
        // time: the sites stay unreachable (fail closed).
        if let Some(t) = &named {
            if t.posture == charter_proto::TimePosture::OnlyThese && !t.sites.is_empty() {
                if let Some(b) = &self.default_browser {
                    let free_runs_it = self.free_time_runs(now_unix, b)?;
                    if free_runs_it && !eff.allowed.contains(b) {
                        eff.allowed.push(b.clone());
                    }
                }
            }
        }
        // Always-available apps run in every time. Inside a named time the
        // device is unlocked, so the lock-only exemption is empty and the
        // composed list would suspend them: keep each one Free time would run
        // runnable, whatever the time's posture says.
        if named.is_some() {
            for pkg in self.always_available_in_time(now_unix) {
                eff.blocked.retain(|b| b != &pkg);
                eff.ask_first.retain(|b| b != &pkg);
                if eff.posture == charter_proto::AppPosture::Allowlist
                    && !eff.allowed.contains(&pkg)
                {
                    eff.allowed.push(pkg);
                }
            }
        }
        if eff.is_paused() {
            if eff.hidden.is_empty() {
                return Ok(String::new());
            }
            eff.blocked.clear();
            eff.allowed.clear();
            eff.holds.clear();
            eff.ask_first.clear();
        }
        serde_json::to_string(&eff).map_err(|e| format!("serialise app policy: {e}"))
    }

    /// The sole ward's LIVE app holds at `now_unix`, as a JSON array of
    /// `{pkg, state, untilUnix}` — "" when there are none.
    ///
    /// Kotlin diffs this against what it last saw so the ward can be told an app
    /// opened and told again when it closed. Deliberately separate from
    /// [`Warden::app_policy`], which has already dissolved holds into lists:
    /// enforcement wants the resolved answer, a notice wants to know a hold is
    /// what caused it.
    pub fn app_holds(&self, now_unix: i64) -> String {
        let Some(g) = self.apps_clause() else {
            return String::new();
        };
        let live = g.live_holds(now_unix.max(0) as u64);
        if live.is_empty() {
            return String::new();
        }
        serde_json::to_string(&live).unwrap_or_default()
    }

    /// The sole ward's per-app RULE suspensions at `now_unix`: the packages whose
    /// `appRules` clause (store_key 6) access evaluates to `Blocked` RIGHT NOW —
    /// blocked outright, OR outside their per-app allowed hours. Schedule-
    /// dependent, so it is recomputed each call (unlike the standing
    /// [`Warden::app_policy`]). Fail-safe: no ward / no clause / a malformed
    /// clause ⇒ an empty set (suspend nothing); a store READ failure ⇒ `Err`,
    /// so Kotlin keeps what it last applied (F1). Kotlin unions this with the
    /// standing per-app policy and suspends the union level-triggered — a package
    /// suspended by EITHER source stays suspended (the D3 per-app dimension).
    pub fn app_rule_suspensions(&self, now_unix: i64) -> Result<Vec<String>, String> {
        self.require_readable_pairing()?;
        let Some(subject) = self.subject else {
            return Ok(Vec::new());
        };
        let stored = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::AppRules.store_key(),
            )
            .map_err(|e| format!("appRules clause unreadable: {e:?}"))?;
        let Some(body) = stored else {
            return Ok(Vec::new());
        };
        // Fail-safe: an absent or unparseable rule set suspends nothing.
        let rules = match serde_json::from_str::<charter_schedule::GrantAppRules>(&body) {
            Ok(r) => r,
            Err(_) => return Ok(Vec::new()),
        };
        Ok(charter_schedule::evaluate_app_rules(&rules, now_unix)
            .into_iter()
            .filter_map(|(pkg, access)| match access {
                charter_schedule::AppAccess::Blocked => Some(pkg),
                charter_schedule::AppAccess::Allowed => None,
            })
            .collect())
    }

    /// The sole ward's tethering posture at `now_unix`: `"blocked"`, `"raw"`,
    /// or `"filtered"` (the `tethering` clause, store_key 7). Time-boxed grants
    /// end AT their `until`, so this is recomputed per tick like the app rules.
    /// Fail-safe: no ward / no clause / a malformed clause ⇒ `"blocked"`.
    pub fn tethering_mode(&self, now_unix: i64) -> &'static str {
        let Some(subject) = self.subject else {
            return "blocked";
        };
        let stored = self.child_clauses.get_child_clause(
            &subject.to_hex(),
            charter_proto::ClauseKind::Tethering.store_key(),
        );
        let Ok(Some(body)) = stored else {
            return "blocked";
        };
        let grant = match serde_json::from_str::<charter_schedule::GrantTethering>(&body) {
            Ok(g) => g,
            Err(_) => return "blocked",
        };
        match charter_schedule::evaluate_tethering(Some(&grant), now_unix.max(0) as u64) {
            charter_schedule::TetherMode::Blocked => "blocked",
            charter_schedule::TetherMode::Raw => "raw",
            charter_schedule::TetherMode::Filtered => "filtered",
        }
    }

    /// The sole ward's Wi-Fi / Bluetooth posture (the `connections` clause,
    /// store_key 18) as `{"wifi": saved|secured|any, "bluetooth": paired|any}`.
    ///
    /// No ward or no clause is `any` / `any`: what every ward had before the
    /// clause existed. A clause that is stored but malformed is the careful
    /// tier, `saved` / `paired`, never open. A store that will not READ is an
    /// `Err`: the caller keeps whatever it last applied rather than flapping a
    /// restriction on one transient I/O error.
    pub fn connections_posture(&self) -> Result<charter_schedule::ConnectionsPosture, String> {
        use charter_schedule::{evaluate_connections_json, ConnectionsPosture};
        let Some(subject) = self.subject else {
            return Ok(ConnectionsPosture::OPEN);
        };
        match self.child_clauses.get_child_clause(
            &subject.to_hex(),
            charter_proto::ClauseKind::Connections.store_key(),
        ) {
            Ok(body) => Ok(evaluate_connections_json(body.as_deref())),
            Err(e) if clause_error_is_malformed(&e) => Ok(ConnectionsPosture::CAREFUL),
            Err(e) => Err(format!("connections clause unreadable: {e:?}")),
        }
    }

    /// The sole ward's debugging posture at `now_unix` (the `debugging` clause,
    /// store_key 16), as the values defined once in `lib.rs` (above
    /// `DEBUGGING_BLOCKED`): `0` allowed with no end, `>0` allowed until that
    /// unix second, `-1` blocked, `-2` hold. Recomputed per tick so a window
    /// ends AT its `until`. Fail-closed: no ward / no clause / a malformed
    /// clause (including one that will not parse) / one issued before the
    /// current pairing / an unreadable pairing ⇒ blocked. The clause is cached
    /// per device (it is addressed to one device), so a device that was never
    /// sent one stays blocked.
    ///
    /// The one exception is a store that will not READ (an I/O error): that is
    /// hold, because blocking turns adb off and nothing here can turn it back
    /// on, so one transient EIO would end a guardian-opened window for good.
    /// The hold is bounded ([`DebuggingMemory::on_read_error`]): it never
    /// outlives a blocked answer or an expired `until`, and the
    /// [`MAX_DEBUGGING_HOLDS`]+1th in a row blocks.
    pub fn debugging_until(&self, now_unix: i64) -> i64 {
        use crate::DEBUGGING_BLOCKED;
        let Some(subject) = self.subject else {
            return DEBUGGING_BLOCKED;
        };
        let read = self.child_clauses.get_child_clause(
            &subject.to_hex(),
            charter_proto::ClauseKind::Debugging.store_key(),
        );
        let mut memory = self
            .debugging_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match read {
            Ok(body) => memory.record(self.debugging_answer(body, now_unix)),
            // Content that will not parse is malformed, not unreadable.
            Err(e) if clause_error_is_malformed(&e) => memory.record(DEBUGGING_BLOCKED),
            Err(_) => memory.on_read_error(now_unix),
        }
    }

    /// The answer for a clause the store READ (`None` = never stored).
    fn debugging_answer(&self, body: Option<String>, now_unix: i64) -> i64 {
        use crate::DEBUGGING_BLOCKED;
        let Some(body) = body else {
            return DEBUGGING_BLOCKED;
        };
        let Ok(grant) = serde_json::from_str::<charter_schedule::GrantDebugging>(&body) else {
            return DEBUGGING_BLOCKED;
        };
        // The pairing floor (the same one `try_apply_releases` applies): a
        // re-paired device keeps its machine key, its broker refetches from
        // the start, and the guardian re-sends the other kinds on claim but
        // never this one. An `allow: true` from before the unpairing would
        // otherwise open adb again while the guardian's record says off.
        if grant.issued_at < self.paired_at {
            return DEBUGGING_BLOCKED;
        }
        if !charter_schedule::evaluate_debugging(Some(&grant), now_unix.max(0) as u64) {
            return DEBUGGING_BLOCKED;
        }
        // Allowed. An `until` that cannot be a positive i64 is not a window
        // we can report; an overlong one is clamped rather than wrapped.
        match grant.until {
            Some(u) => i64::try_from(u).unwrap_or(i64::MAX).max(1),
            None => 0,
        }
    }

    /// Kotlin's read-back of DISALLOW_DEBUGGING_FEATURES (`None` = it would
    /// not read). Rides STATUS as `debuggingOpen`.
    pub fn set_debugging_open(&mut self, open: Option<bool>) {
        self.debugging_open = open;
    }

    // ---- screen-lock reset (contract "Screen-lock reset") ------------------

    /// The screen-lock ledger, read again first if the last read failed.
    fn screen_lock_ledger(&mut self) -> Option<&mut crate::screen_lock::Ledger> {
        if self.screen_lock.is_none() {
            self.screen_lock = self.screen_lock_store.load().ok();
        }
        self.screen_lock.as_mut()
    }

    /// Write the screen-lock ledger; a write that lands clears the dirty flag
    /// (it carries every in-memory result).
    fn save_screen_lock(&mut self, next: &crate::screen_lock::Ledger) -> bool {
        let ok = self.screen_lock_store.save(next);
        if ok {
            self.screen_lock_dirty = false;
        }
        ok
    }

    /// Retry a platform result that did not reach disk (each tick).
    fn flush_screen_lock(&mut self) {
        if !self.screen_lock_dirty {
            return;
        }
        if let Some(l) = self.screen_lock.clone() {
            self.save_screen_lock(&l);
        }
    }

    /// Authenticate and record one SCREEN_LOCK_RESET, from a relay poll or
    /// the local link, and say what to ACK.
    ///
    /// Unauthentic, malformed or from before the current pairing: nothing is
    /// recorded (`refused`). An id already recorded: nothing changes
    /// (`unchanged`) — the relays re-deliver every wrap for two days, and the
    /// link may resend. Otherwise exactly one outcome is recorded for the id:
    /// `rejected_time` (`expired`), `superseded` (`superseded`), `failed`
    /// (`failed`: the sealed PIN would not open with this machine's key, or
    /// held no PIN; the floor stays put) or `accepted` (`applied`). The seal
    /// is opened only for a reset that would otherwise be accepted, so a
    /// re-delivery never yields a plaintext. An accepted reset's floor and
    /// ring entry are written BEFORE it is parked for Kotlin; if that write
    /// fails it is not parked (`failed`), and the guardian, seeing no result,
    /// sends again. Any other outcome whose write fails is not kept either
    /// (`failed`): the next delivery decides it afresh, rather than a restart
    /// forgetting what the guardian was told. A newer accepted reset replaces
    /// one Kotlin has not taken yet, which is then recorded `superseded`.
    ///
    /// Nothing here logs or returns the event's content.
    pub(crate) fn absorb_screen_lock_reset(
        &mut self,
        event: &NostrEvent,
        now: u64,
    ) -> charter_link::AckResult {
        use crate::screen_lock::{audit_tags, Admission, Pending};
        use charter_link::AckResult;
        use charter_proto::ScreenLockResetResult as R;

        let Some(guardian) = self.guardian else {
            return AckResult::Refused;
        };
        let machine = self.signer.pubkey();
        let Ok(payload) = charter_verify::authenticate_screen_lock_reset(
            event,
            &guardian,
            &machine,
            self.paired_at,
        ) else {
            return AckResult::Refused;
        };
        let Some(mut next) = self.screen_lock_ledger().cloned() else {
            return AckResult::Failed;
        };
        let (result, ack, opened) = match next.decide(&payload, now) {
            Admission::Duplicate => return AckResult::Unchanged,
            Admission::RejectedTime => (R::RejectedTime, AckResult::Expired, None),
            Admission::Superseded => (R::Superseded, AckResult::Superseded, None),
            Admission::Accepted => {
                let opened = self
                    .machine_sk
                    .as_deref()
                    .ok_or(charter_transport::ScreenLockSealError::BadKey)
                    .and_then(|sk| charter_transport::open_screen_lock_pin(sk, &payload));
                match opened {
                    Ok(pin) => (R::Accepted, AckResult::Applied, Some(pin)),
                    Err(e) => {
                        eprintln!(
                            "charter: a screen-lock reset's PIN would not open ({})",
                            e.as_str()
                        );
                        (R::Failed, AckResult::Failed, None)
                    }
                }
            }
        };
        next.record(&payload, result, now);
        let replaced = if opened.is_some() {
            self.screen_lock_pending
                .as_ref()
                .map(|old| old.id.clone())
                .filter(|old| next.settle(old, R::Superseded, now))
        } else {
            None
        };
        if !self.save_screen_lock(&next) {
            // Nothing is kept: the next delivery decides it afresh.
            return AckResult::Failed;
        }
        self.screen_lock = Some(next);
        if let Some(pin) = opened {
            self.screen_lock_pending = Some(Pending::new(&payload, pin));
            if let Some(old) = replaced {
                self.journal_audit(audit_tags(R::Superseded, &old, now), "screen-lock");
            }
        } else {
            self.journal_audit(audit_tags(result, &payload.id, now), "screen-lock");
        }
        ack
    }

    /// Every SCREEN_LOCK_RESET a relay round delivered, through
    /// [`Warden::absorb_screen_lock_reset`]. Returns a diagnostic for the
    /// poll's `reason` (counts by result only; empty when every one was a
    /// re-delivery).
    fn absorb_screen_lock_resets(&mut self, resets: &[(NostrEvent, PubKey)], now: u64) -> String {
        use charter_link::AckResult;
        let mut counts: Vec<(&'static str, u32)> = Vec::new();
        for (event, _seal_author) in resets {
            let r = self.absorb_screen_lock_reset(event, now);
            if r == AckResult::Unchanged {
                continue;
            }
            match counts.iter_mut().find(|(k, _)| *k == r.as_str()) {
                Some((_, n)) => *n += 1,
                None => counts.push((r.as_str(), 1)),
            }
        }
        if counts.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        format!("screen-lock resets: {}", parts.join(", "))
    }

    /// `charterTakeScreenLockReset`: the parked reset as
    /// `{"id":"…","newPin":"…","ts":N}`, cleared as it is taken, or `""` when
    /// none is parked.
    pub fn take_screen_lock_reset(&mut self) -> zeroize::Zeroizing<String> {
        self.screen_lock_pending
            .take()
            .map(|p| p.to_json())
            .unwrap_or_else(|| zeroize::Zeroizing::new(String::new()))
    }

    /// `charterReportScreenLockReset`: Kotlin's final answer for a reset it
    /// took. Replaces that id's `accepted` (and nothing else) and queues the
    /// `screenlock.reset` AUDIT. `Ok(false)` when the ring holds no
    /// `accepted` entry for the id: one final outcome per id, ever. `Err` for
    /// a result outside `applied | failed | not_ready | notice_failed`, a
    /// malformed id, or a ledger that will not read.
    pub fn report_screen_lock_reset(
        &mut self,
        id: &str,
        result: &str,
        at: u64,
    ) -> Result<bool, String> {
        let Some(r) =
            charter_proto::ScreenLockResetResult::parse(result).filter(|r| r.is_platform_report())
        else {
            return Err("unknown screen-lock reset result".into());
        };
        if !charter_proto::is_valid_reset_id(id) {
            return Err("malformed screen-lock reset id".into());
        }
        let Some(mut next) = self.screen_lock_ledger().cloned() else {
            return Err("the screen-lock record will not read".into());
        };
        if !next.settle(id, r, at) {
            return Ok(false);
        }
        // Kept in memory even if the write fails (STATUS carries it, and the
        // AUDIT goes out); each tick then retries the write, so a restart
        // does not bring the `accepted` back.
        if !self.save_screen_lock(&next) {
            self.screen_lock_dirty = true;
        }
        self.screen_lock = Some(next);
        self.journal_audit(crate::screen_lock::audit_tags(r, id, at), "screen-lock");
        Ok(true)
    }

    /// `charterSetScreenLockState`: what the platform says, for STATUS
    /// `screenLockSecure` / `screenLockResetReady` /
    /// `screenLockResetSupported`. Whether any changed (a change goes out on
    /// the next poll, past the heartbeat throttle).
    pub fn set_screen_lock_state(
        &mut self,
        secure: bool,
        reset_ready: bool,
        reset_supported: bool,
    ) -> bool {
        let changed = self.screen_lock_secure != Some(secure)
            || self.screen_lock_reset_ready != Some(reset_ready)
            || self.screen_lock_reset_supported != Some(reset_supported);
        self.screen_lock_secure = Some(secure);
        self.screen_lock_reset_ready = Some(reset_ready);
        self.screen_lock_reset_supported = Some(reset_supported);
        changed
    }

    /// The ward-facing "your charter" mirror (spec D8): live lock state,
    /// minutes left, and the weekly schedule lines — rendered by the SHARED
    /// spine composer (`charter_spine::lock_info`), so the ward's phone and
    /// the Linux lock panel phrase the week identically. `""` when no charter
    /// is configured yet (the ward sees "no charter yet", never a guess).
    pub fn schedule_view(&self, now: i64) -> String {
        let Some(subject) = self.subject else {
            return String::new();
        };
        let Ok(found) = self.ward_clauses(&subject.to_hex()) else {
            return String::new();
        };
        let (schedule, budget) = resolve_effective(&found, &self.ledger_tz);
        // A valid `buckets` clause is its own liveness signal here too — the
        // same fourth condition `tick()`/`time_left()` already carry (Task 9
        // review round): this is the D8 "Your charter" mirror BOTH the phone
        // screen and the home-screen widget render from, so a buckets-only
        // ward ("Play is an hour a day", nothing else) headlined "No charter
        // set yet" directly above its own correctly-metered named-times rows
        // — an active, actively-contradicted lie sitting right next to the
        // truth.
        if schedule.is_none() && budget.is_none() && self.buckets_clause().is_none() {
            return String::new();
        }
        let tl = self.time_left(now);
        let used_today = self.usage.as_ref().map(|u| u.used_today(now)).unwrap_or(0);
        let info = charter_spine::lock_info::lock_info(
            schedule.as_ref(),
            budget.as_ref(),
            tl.next_open_secs,
            used_today,
            now,
        );
        // Out-of-hours (spec 2026-08-03): the WEEK counters, straight off
        // this device's own ledger — raw numbers, not a pre-formatted
        // sentence, so Kotlin's `GroupMirror.outOfHoursLine` can render the
        // ward's line with the exact same wording as the guardian's
        // (`outOfHoursLine` in `insights/usageHistory.ts`). Zero before the
        // first tick / with no ledger loaded yet, same as every other
        // pre-tick default on this surface.
        let (oh_nights, oh_week_secs) = self
            .usage
            .as_ref()
            .map(|u| (u.out_of_hours_nights_week(), u.out_of_hours_week_secs()))
            .unwrap_or((0, 0));
        let mut view = serde_json::json!({
            "locked": tl.locked,
            // -1 (never a clamped 0) when the WHOLE DEVICE carries no time
            // wall at all — a buckets-only ward, or (pre-existing, same fix)
            // a schedule/budget combo that is itself unbounded. `0` would
            // read as "about to lock any second", which is the opposite of
            // what an unbounded charter means; -1 is the same "unset, never
            // 0" sentinel every other view on this surface already uses
            // (e.g. `BucketView.weekLimitSeconds`).
            "minutesLeft": if tl.effective_secs < 0 { -1 } else { tl.effective_secs / 60 },
            "secondsLeft": tl.effective_secs,
            "detail": info.detail,
            "lines": info.lines,
            "outOfHoursNightsWeek": oh_nights,
            "outOfHoursWeekSecs": oh_week_secs,
        });
        // §Times: unlocked in a named time, the home surface says which, until
        // when, and (for `onlyThese`) what is allowed. Keys are added only
        // then, so a ward that uses no times gets a byte-identical view.
        if let Some((ctx, verdict)) = self.read_verdict(now) {
            if let (Some(id), Some(times)) = (verdict.active_time.as_deref(), ctx.times.as_ref()) {
                if let Some(named) = times.get(id) {
                    let tz = ctx
                        .schedule
                        .as_ref()
                        .map(|s| s.tz.as_str())
                        .unwrap_or(self.ledger_tz.as_str());
                    view["activeTime"] = serde_json::json!(id);
                    view["activeLabel"] = serde_json::json!(named.label);
                    if verdict.rem.schedule_secs >= 0 {
                        let until = crate::times::hhmm_at(tz, now + verdict.rem.schedule_secs);
                        view["timeLine"] =
                            serde_json::json!(format!("{} until {until}", named.label));
                    }
                    // Name only what will really run: the enforcer unions the
                    // per-app rules and the spent buckets on top of the
                    // composed list, so an app either has blocked is left off
                    // (an unreadable answer leaves the line as it was).
                    let not_running: std::collections::HashSet<String> = self
                        .app_rule_suspensions(now)
                        .unwrap_or_default()
                        .into_iter()
                        .chain(self.bucket_suspensions(now).unwrap_or_default())
                        .collect();
                    let mut shown = named.clone();
                    shown.apps.retain(|p| !not_running.contains(p));
                    let mut allowed = crate::times::allowed_labels(&shown, |pkg| {
                        self.installed_apps
                            .iter()
                            .find(|a| a.pkg == pkg)
                            .map(|a| a.label.clone())
                    });
                    if named.posture == charter_proto::TimePosture::OnlyThese {
                        // Always-available apps run in every time; say so. An
                        // app this phone does not have is not named: a package
                        // id means nothing to the ward.
                        for pkg in self.always_available_in_time(now) {
                            if named.apps.contains(&pkg) || not_running.contains(&pkg) {
                                continue;
                            }
                            let Some(label) = self
                                .installed_apps
                                .iter()
                                .find(|a| a.pkg == pkg)
                                .map(|a| a.label.clone())
                            else {
                                continue;
                            };
                            if !allowed.contains(&label) {
                                allowed.push(label);
                            }
                        }
                    }
                    if !allowed.is_empty() {
                        view["allowed"] = serde_json::json!(allowed);
                    }
                }
            }
        }
        serde_json::to_string(&view).unwrap_or_default()
    }

    /// The ward's lifeline numbers (`lifeline` clause, store_key 9) as JSON
    /// `[{"label":…,"number":…}]`, or `""` when unpaired / no clause /
    /// malformed. The lock screen renders one call button per entry, so this
    /// is fail-closed: a body that doesn't validate renders NO buttons rather
    /// than a garbage dial string (spec D9).
    pub fn lifeline(&self) -> String {
        let Some(subject) = self.subject else {
            return String::new();
        };
        let stored = self.child_clauses.get_child_clause(
            &subject.to_hex(),
            charter_proto::ClauseKind::Lifeline.store_key(),
        );
        // NUMBERS stay fail-closed — a body that doesn't validate must never
        // render a garbage dial string. BREAK-GLASS and the EMERGENCY-SERVICES
        // button do not: a device with no lifeline clause (or a broken one)
        // still gets the escape hatch and the platform's emergency number, or
        // the ward has no way out when the device can't reach the relay. So an
        // absent/unusable clause yields a view with the safety net and nothing
        // else, rather than no view at all.
        let parsed = match &stored {
            Ok(Some(body)) => serde_json::from_str::<charter_proto::LifelineBody>(body)
                .ok()
                .filter(lifeline_usable),
            _ => None,
        };
        let Some(parsed) = parsed else {
            return serde_json::json!({
                "numbers": [],
                "emergencyServices": true,
                "torch": false,
                "breakGlass": charter_proto::BreakGlassCfg::safety_net(),
            })
            .to_string();
        };
        // v2 (2026-07-24): the shade needs the emergency-services flag and the
        // break-glass config alongside the numbers. Emitted as an OBJECT;
        // Kotlin accepts both this and the legacy bare array so an in-flight
        // .so/APK mismatch can never blank the lifeline (fail-closed would
        // mean no way to call a guardian — the one thing that must not break).
        serde_json::json!({
            "numbers": parsed.numbers,
            // Absent means ON: only an explicit `false` hides the emergency
            // number, so a family that never opened the lifeline still has one.
            "emergencyServices": parsed.emergency_services.unwrap_or(true),
            "torch": parsed.torch.unwrap_or(false),
            // Absent means ON (see `BreakGlassCfg::safety_net`), so a guardian
            // who configured numbers but never thought about the escape hatch
            // still leaves one.
            "breakGlass": parsed
                .break_glass
                .clone()
                .unwrap_or_else(charter_proto::BreakGlassCfg::safety_net),
        })
        .to_string()
    }

    /// The ward breaks the glass. Returns the JSON the shade renders:
    /// `{"allowed":true,"scope":…,"secsLeft":…,"journaled":bool}`, or
    /// `{"allowed":false,"reason":"not-enabled"}`. Never blocked by the
    /// network — the unlock is immediate and the guardian's audit is spooled
    /// durably for the next poll. Refused only when the guardian hasn't
    /// enabled it (fail-closed on config, never on connectivity).
    ///
    /// `journaled` is whether the audit reached the journal. When it is false
    /// the guardian may never be told, and the shade must not say they have
    /// been. A reader that finds it absent treats it as true.
    pub fn break_glass(&mut self, now: u64) -> String {
        let cfg = self.break_glass_cfg();
        let Some((scope, duration_secs)) = cfg else {
            return serde_json::json!({
                "allowed": false,
                "reason": "not-enabled",
            })
            .to_string();
        };
        let w = crate::breakglass::Window {
            at: now,
            scope: scope.clone(),
            duration_secs,
        };
        self.break_glass.open(&w);
        // Loud, but never blocking: spooled now, emitted on the next poll
        // (or immediately after, if the phone is online).
        // `now` rides in the audit so the guardian sees when it was pressed,
        // not when the wrap was eventually built and published.
        let journaled = self.journal_audit(
            crate::breakglass::audit_tags(&scope, duration_secs, now),
            "break-glass",
        );
        serde_json::json!({
            "allowed": true,
            "scope": scope,
            "secsLeft": duration_secs,
            "journaled": journaled,
        })
        .to_string()
    }

    /// The ward used the shade's own emergency-call control: its hold and cancel
    /// window completed, and the ward app asked the phone to open its
    /// emergency dialler (not proof the dialler appeared or a call was
    /// placed). Journals the
    /// `call.emergency` audit, `at` = the press time, for the next poll to
    /// build and send, whatever the network is doing. Returns
    /// `{"ok":true}`, or `{"ok":false,"reason":"not-paired"}` when there is no
    /// guardian to tell (as with [`Warden::break_glass`], an unpaired device
    /// spools nothing); the same refusal covers a journal that would not
    /// write. It never touches the network and never blocks the call.
    pub fn emergency_call_used(&mut self, now: u64) -> String {
        if self.subject.is_none() {
            return serde_json::json!({"ok": false, "reason": "not-paired"}).to_string();
        }
        if !self.journal_audit(
            crate::breakglass::emergency_call_audit_tags(now),
            "emergency-call",
        ) {
            return serde_json::json!({"ok": false, "reason": "not-journaled"}).to_string();
        }
        "{\"ok\":true}".to_string()
    }

    /// Journal a device audit for the next poll, and say so when the journal
    /// would not write (a full disk, a missing directory): the unlock or the
    /// press still happens, but a guardian who is never told should not also
    /// be silent in the log. Whether it was journaled.
    fn journal_audit(&self, tags: Vec<Vec<String>>, what: &str) -> bool {
        // Nobody to tell: an audit journaled now would carry no guardian, and
        // go to whoever pairs next (a screen-lock outcome that reaches the
        // warden after a release, for one). Refuse it, as an unpaired phone
        // spools nothing.
        let Some(guardian) = self.guardian_hex() else {
            eprintln!("charter: {what} audit not journaled: this phone is not paired");
            return false;
        };
        let ok = self.break_glass.queue_audit(tags, Some(&guardian));
        if !ok {
            eprintln!(
                "charter: {what} audit could not be journaled; the guardian will not be told of it"
            );
        }
        ok
    }

    /// The guardian this phone is paired to, as the hex public key a journaled
    /// audit is stamped with.
    fn guardian_hex(&self) -> Option<String> {
        self.guardian.map(|g| g.to_hex())
    }

    /// The guardian-configured break-glass, if enabled: `(scope, secs)`.
    fn break_glass_cfg(&self) -> Option<(String, u64)> {
        let subject = self.subject?;
        // Absent, unparseable or invalid lifeline still leaves the safety net
        // up: the escape hatch must not depend on a guardian having configured
        // anything, because the device that most needs it is the one nobody
        // finished setting up. Only an explicit `enabled: false` removes it.
        let bg = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Lifeline.store_key(),
            )
            .ok()
            .flatten()
            .and_then(|body| serde_json::from_str::<charter_proto::LifelineBody>(&body).ok())
            .filter(lifeline_usable)
            .and_then(|p| p.break_glass)
            .unwrap_or_else(charter_proto::BreakGlassCfg::safety_net);
        if !bg.enabled || bg.duration_minutes == 0 {
            return None;
        }
        let scope = match bg.scope {
            charter_proto::BreakGlassScope::Full => crate::breakglass::SCOPE_FULL,
            charter_proto::BreakGlassScope::Calls => crate::breakglass::SCOPE_CALLS,
        };
        Some((scope.to_string(), u64::from(bg.duration_minutes) * 60))
    }

    /// An active FULL-scope override suspends the shade for its window.
    /// `calls` scope changes no enforcement — calls already pass — it only
    /// changes what the shade says.
    fn break_glass_open(&self, now: u64) -> bool {
        self.break_glass
            .window()
            .filter(|w| w.active(now) && w.scope == crate::breakglass::SCOPE_FULL)
            .is_some()
    }

    /// Level-triggered self-update check (#44): if the stored `update` clause
    /// targets our own package at a versionCode ahead of this build, park a
    /// url-sourced install directive. Idempotent — the queue is keyed by
    /// req_id (= the archive's sha256), the Kotlin installer no-ops on
    /// an already-present version, and a device at-or-past the clause does
    /// nothing. Invalid bodies are ignored fail-closed.
    pub fn check_self_update(&mut self, now: u64) {
        // A clause that will not read says nothing about what is wanted: the
        // queue and its back-off stand until it reads again.
        let Ok(wanted) = self.self_update_wanted() else {
            eprintln!(
                "charter: the update clause could not be read; leaving the install queue as it is"
            );
            return;
        };
        // A url install no current clause names is dropped: superseded by a
        // newer one, withdrawn, or already reached.
        for item in self.installs.list(now) {
            if item.source == "url" && wanted.as_ref().map(|w| &w.req_id) != Some(&item.req_id) {
                self.installs.remove(&item.req_id);
            }
        }
        let Some(mut want) = wanted else {
            return;
        };
        want.at = now;
        match self.installs.get(&want.req_id) {
            None => self.installs.put(&want),
            // The same archive re-issued with another url: use it, and a
            // refusal that may have been the old url's is tried again now.
            Some(mut have) if have.url != want.url => {
                have.url = want.url;
                have.terminal = false;
                have.retry_at = None;
                self.installs.update(&have);
            }
            Some(_) => {}
        }
    }

    /// The self-update the stored `update` clause asks for, if it is valid,
    /// for this app, and newer than what runs. `Err` when the clause cannot be
    /// read.
    fn self_update_wanted(&self) -> Result<Option<crate::install::PendingInstall>, ()> {
        let Some(subject) = self.subject else {
            return Ok(None);
        };
        let Some(body) = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Update.store_key(),
            )
            .map_err(|_| ())?
        else {
            return Ok(None);
        };
        Ok(self.self_update_from(&body))
    }

    /// [`Warden::self_update_wanted`] for a stored body.
    fn self_update_from(&self, body: &str) -> Option<crate::install::PendingInstall> {
        let body = serde_json::from_str::<charter_proto::UpdateAppBody>(body).ok()?;
        // An unknown body version installs nothing (fail-closed): serde drops
        // fields it does not know, so a future shape could otherwise read as
        // a perfectly valid v1 directive.
        if body.v != charter_proto::CLAUSE_VERSION
            || body.validate().is_err()
            || body.package_name != OWN_PACKAGE
            || body.version_code <= self.app_version_code
        {
            return None;
        }
        // The queue is filename-keyed and hex-guarded; the archive digest is
        // the natural key — same artifact, same directive, idempotent.
        Some(crate::install::PendingInstall {
            req_id: body.apk_sha256.to_hex(),
            package_name: body.package_name.clone(),
            version_code: Some(body.version_code),
            signer_cert_sha256: body.signer_cert_sha256.to_hex(),
            source: "url".into(),
            url: Some(body.url.clone()),
            apk_sha256: Some(body.apk_sha256.to_hex()),
            at: 0,
            attempts: 0,
            last_error: None,
            terminal: false,
            retry_at: None,
        })
    }

    /// The ward's effective web-content policy rendered as a `DnsFilterPlan`
    /// (the SAME renderer the Linux warden uses — charter-webpolicy). Returns
    /// `{"revision":<hex8>,"plan":{…}}` JSON, or "" when not paired. Kotlin
    /// applies the plan in a DO-pinned VpnService. Fail-closed: an undecodable
    /// or paused clause evaluates to `DnsMode::Locked` (block-all + exceptions).
    #[cfg(test)]
    pub fn web_dns_plan(&self) -> String {
        self.web_dns_plan_at((now_unix_ms() / 1000) as i64)
    }

    /// [`Warden::web_dns_plan`] at `now`: Free time's `content` clause composed
    /// with the named time running at that instant (§Times). An `onlyThese`
    /// time with `sites` turns the plan into an allowlist of the union of every
    /// site's `domains`; an `everythingExcept` time's `denySites` /
    /// `undenySites` move the deny and allow lists. Free time (and any ward
    /// with no times) takes today's path byte for byte.
    pub fn web_dns_plan_at(&self, now: i64) -> String {
        let Some(subject) = self.subject else {
            return String::new();
        };
        let locked_plan = || {
            wrap_plan(&charter_webpolicy::render_dns_filter(
                &charter_content::EffectiveWebPolicy::locked(),
            ))
        };
        // Which time is running. A clause store that will not read is not
        // "Free time": it fails CLOSED like every other read error here.
        let named = match self.active_named_time(now) {
            Ok(n) => n,
            Err(_) => return locked_plan(),
        };
        // Cached, signature-verified curator lists (ingested by the broker).
        let lists: Vec<charter_content::CuratorList> = self
            .curator_lists
            .all_lists()
            .unwrap_or_default()
            .iter()
            .filter_map(|j| serde_json::from_str::<charter_content::CuratorList>(j).ok())
            .collect();
        // The stored content clause; absent ⇒ unrestricted (no web constraint yet).
        let stored = match self.stored_content_clause(&subject) {
            Ok(body) => body,
            // A store/envelope read error is fail-CLOSED: block all (minus
            // exceptions) rather than silently drop web filtering while the
            // device still appears enforced.
            Err(_) => return locked_plan(),
        };
        let clause_json = match (stored, named) {
            // Free time: the clause as stored, or no web constraint yet.
            (None, None) => {
                let plan = charter_webpolicy::render_dns_filter(
                    &charter_content::EffectiveWebPolicy::unrestricted(),
                );
                return wrap_plan(&plan);
            }
            (Some(body), None) => body,
            (stored, Some(t)) => {
                // A Free clause that will not parse stays fail-CLOSED: a named
                // time composes over a policy it can read, never over a guess.
                let free = match stored
                    .as_deref()
                    .map(serde_json::from_str::<charter_content::GrantContent>)
                {
                    None => None,
                    Some(Ok(c)) => Some(c),
                    Some(Err(_)) => return locked_plan(),
                };
                match charter_proto::compose_content(free.as_ref(), &t) {
                    Some(c) => serde_json::to_string(&c).unwrap_or_default(),
                    // Nothing to constrain: Free has no content clause and the
                    // time adds none.
                    None => {
                        let plan = charter_webpolicy::render_dns_filter(
                            &charter_content::EffectiveWebPolicy::unrestricted(),
                        );
                        return wrap_plan(&plan);
                    }
                }
            }
        };
        // evaluate_content_json fails CLOSED (locked) on any decode error.
        let eff = charter_content::evaluate_content_json(&clause_json, &lists);
        let plan = charter_webpolicy::render_dns_filter(&eff);
        wrap_plan(&plan)
    }

    /// Kotlin's report of the other visible packages (a JSON string array).
    /// Anything that will not parse reads as none.
    pub fn set_visible_packages(&mut self, json: &str) {
        self.visible_pkgs = serde_json::from_str(json).unwrap_or_default();
    }

    /// Kotlin's report of the apps a rule names that it cannot suspend (a
    /// JSON string array), carried in STATUS. Anything that will not parse
    /// reads as none; the list is sorted, deduplicated and bounded.
    pub fn set_unenforceable_apps(&mut self, json: &str) {
        let mut pkgs: Vec<String> = serde_json::from_str::<Vec<String>>(json)
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty() && p.len() <= 256)
            .collect();
        pkgs.sort();
        pkgs.dedup();
        pkgs.truncate(16);
        self.unenforceable_apps = pkgs;
    }

    /// Kotlin reports, every tick, whether the platform grants this app usage
    /// access. Without it the foreground cannot be read: the tick then charges
    /// all screen-on time to the budget, and after a short grace locks a ward
    /// with a budget or groups until it is back. STATUS says so.
    pub fn set_usage_access(&mut self, held: bool) {
        self.usage_access_off = !held;
    }

    /// Kotlin reports the device's default browser package (resolved from the
    /// platform's `http` handler) each slow tick. `None`/blank clears it. It is
    /// only ever ADDED to an `onlyThese` time's allowed apps when that time
    /// lists sites; unknown means the sites cannot be opened, not that some
    /// browser is guessed.
    pub fn set_default_browser(&mut self, pkg: &str) {
        let pkg = pkg.trim();
        self.default_browser = (!pkg.is_empty() && pkg.len() <= 256).then(|| pkg.to_string());
    }

    /// The ward's content clause, from whichever of its two homes holds the
    /// newer one.
    ///
    /// `content` is machine-wide in the contract, so a clause that arrives
    /// without a `subject` — which is every web clause the guardian app sends
    /// today, because it has no dependant pubkey to give — is stored by the
    /// shared broker in the MACHINE-WIDE clause store, the one `charterd`
    /// reads. Reading only the ward's per-child slot (where the legacy
    /// direct-ingest path, and a clause that does name the ward, land) left
    /// every guardian-set web rule on Android accepted, stored and never
    /// enforced: the DNS plan stayed "unrestricted".
    ///
    /// Newest `issuedAt` wins, like every other clause. A record whose
    /// `issuedAt` cannot be read wins outright, so a garbled clause reaches
    /// `evaluate_content_json` and fails CLOSED rather than being passed over
    /// for an older, looser one. A read error on EITHER store is an error.
    fn stored_content_clause(&self, subject: &PubKey) -> Result<Option<String>, ()> {
        let key = charter_proto::ClauseKind::Content.store_key();
        let per_ward = self
            .child_clauses
            .get_child_clause(&subject.to_hex(), key)
            .map_err(|_| ())?;
        let machine_wide = self.machine_clauses.get_clause(key).map_err(|_| ())?;
        let issued_at = |json: &str| {
            serde_json::from_str::<serde_json::Value>(json)
                .ok()
                .and_then(|v| v.get("issuedAt").and_then(|x| x.as_u64()))
                .unwrap_or(u64::MAX)
        };
        Ok(match (per_ward, machine_wide) {
            (Some(a), Some(b)) => Some(if issued_at(&b) > issued_at(&a) { b } else { a }),
            (a, b) => a.or(b),
        })
    }

    /// Kotlin reports the device's installed launchable apps (JSON
    /// `[{"pkg":…,"label":…}]`) each slow tick; they ride the next STATUS so the
    /// guardian can pick apps by name (D3). Malformed input keeps the last list.
    pub fn set_installed_apps(&mut self, apps_json: &str) {
        if let Ok(apps) = serde_json::from_str::<Vec<charter_proto::AppRef>>(apps_json) {
            self.installed_apps = apps;
        }
    }

    /// Kotlin reports what changed during the install window this side is
    /// tracking (it alone can read package install times). Malformed input
    /// keeps the last account rather than blanking it — a guardian who has been
    /// shown "2 apps installed" must never see that silently become "nothing".
    /// Record that the warden is running under platform boot number
    /// `boot_count`, and count any boots it missed (S1).
    ///
    /// The warden cannot witness its own absence. In Android safe mode every
    /// third-party package is disabled — a Device Owner included — so there
    /// is no tick to notice, nothing suspended, no lock, and no report. What
    /// the platform keeps regardless is `Settings.Global.BOOT_COUNT`, which
    /// increments on every boot whether or not we ran. So: remember the count
    /// we last ran under, and treat any daylight beyond the expected +1 as
    /// boots that happened without us.
    ///
    /// The three cases that are NOT a gap, all of them ordinary:
    /// - the same count again — the service restarted inside one boot
    ///   (crash-restart, `START_STICKY`, an update), which is not a boot;
    /// - exactly one more — the normal reboot, which we are running through
    ///   right now;
    /// - a count that went BACKWARDS — the counter itself was reset (a wipe
    ///   or a restore), so there is no baseline to compare against and we
    ///   take the new one rather than reporting a spurious gap.
    ///
    /// First run has no baseline and can only start one; a phone that was
    /// used before Charter arrived is not owed an accusation about it.
    pub fn note_boot(&mut self, boot_count: u64, now: u64) {
        let prev = self.boot_watch;
        // No baseline yet (fresh install, or a counter the platform doesn't
        // give us): start one, report nothing.
        if prev.last_boot_count == 0 || boot_count == 0 {
            self.boot_watch = BootWatch {
                last_boot_count: boot_count,
                ..prev
            };
            save_boot_watch(&self.base, &self.boot_watch);
            return;
        }
        let missed = boot_count.saturating_sub(prev.last_boot_count + 1);
        self.boot_watch = BootWatch {
            last_boot_count: boot_count,
            unexplained_boots: prev
                .unexplained_boots
                .saturating_add(missed.min(u32::MAX as u64) as u32),
            last_noticed_at: if missed > 0 {
                now
            } else {
                prev.last_noticed_at
            },
        };
        if self.boot_watch != prev {
            save_boot_watch(&self.base, &self.boot_watch);
        }
    }

    /// The boot watch as STATUS reports it — `None` while the device has
    /// never booted unwarded, which is the ordinary state.
    fn enforcement_gap(&self) -> Option<charter_proto::EnforcementGap> {
        (self.boot_watch.unexplained_boots > 0).then_some(charter_proto::EnforcementGap {
            unexplained_boots: self.boot_watch.unexplained_boots,
            last_noticed_at: self.boot_watch.last_noticed_at,
        })
    }

    pub fn set_install_window(&mut self, report_json: &str) {
        if let Ok(r) = serde_json::from_str::<charter_proto::InstallWindowReport>(report_json) {
            self.install_window = Some(r);
        }
    }

    /// Track the install window as this device SEES it, and hand Kotlin the
    /// span to account for: `{"startedAt":N,"endedAt":N|null,"open":bool}`, or
    /// `{}` when no window has ever been opened here.
    ///
    /// Level-triggered off `maintenance_open`, and it writes the local slot on
    /// each edge. Recording locally is what makes the account survive the
    /// guardian pressing Close: that publishes a NEWER maintenance clause whose
    /// `issuedAt` is the close time, so the open clause — and with it the real
    /// start — is gone from the store the moment it lands.
    pub fn maintenance_span(&mut self, now: u64) -> String {
        let Some(subject) = self.subject else {
            return "{}".into();
        };
        let subject_hex = subject.to_hex();
        let key = charter_proto::MAINTENANCE_SPAN_STORE_KEY;
        let open = self.maintenance_open(now);
        let stored = self
            .child_clauses
            .get_child_clause(&subject_hex, key)
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_str::<charter_proto::MaintenanceSpan>(&b).ok());

        let span = match (open, stored) {
            // Still open and already recorded — leave the start where it is.
            (true, Some(span)) if span.ended_at.is_none() => span,
            // Open, but the last one we recorded is closed (or there is none):
            // this is a NEW window, starting the moment we saw it.
            (true, _) => {
                let span = charter_proto::MaintenanceSpan {
                    started_at: now,
                    ended_at: None,
                };
                self.put_maintenance_span(&subject_hex, now, &span);
                span
            }
            // Shut, and the one we recorded was still open: close it HERE, so
            // the account is bounded by when the lock actually came back.
            (false, Some(span)) if span.ended_at.is_none() => {
                let closed = charter_proto::MaintenanceSpan {
                    started_at: span.started_at,
                    ended_at: Some(now),
                };
                self.put_maintenance_span(&subject_hex, now, &closed);
                closed
            }
            // Shut, already closed — the last window's account, still reportable.
            (false, Some(span)) => span,
            // Shut and nothing ever recorded.
            (false, None) => return "{}".into(),
        };

        // The window's real end, straight from the clause — NOT the span's
        // start plus the cap. Only meaningful while open; once shut, the ward
        // has no notice to put a number on.
        let until = if span.ended_at.is_none() {
            self.maintenance_body().map(|b| b.until_unix)
        } else {
            None
        };
        serde_json::json!({
            "startedAt": span.started_at,
            "endedAt": span.ended_at,
            "untilUnix": until,
            "open": span.ended_at.is_none(),
        })
        .to_string()
    }

    /// The slot's `issued_at` is the write time, so the store's monotonic floor
    /// accepts the close after the open. A failed write is not fatal: the next
    /// tick retries, and until then the account simply reports the older span.
    fn put_maintenance_span(
        &mut self,
        subject_hex: &str,
        now: u64,
        span: &charter_proto::MaintenanceSpan,
    ) {
        let body = serde_json::to_string(span).unwrap_or_default();
        let _ = self.child_clauses.put_child_clause(
            subject_hex,
            charter_proto::MAINTENANCE_SPAN_STORE_KEY,
            now,
            &body,
        );
    }

    /// Submit a brokered request ("ask for more time"). Persists Pending
    /// BEFORE publishing (M16); returns the reqId hex.
    ///
    /// A refusal comes back TYPED (G-7): the broker's rate-limit wording is
    /// written for the ward to read, and it used to reach Kotlin as the
    /// `Debug` string `RateLimited("…")`, so every refusal read "Couldn't
    /// reach your guardian" — telling a ward who had asked twelve times to
    /// try again at once.
    ///
    /// The whole ask under whatever lock the caller holds (tests); production
    /// goes through [`submit_request_locked`].
    #[cfg(test)]
    pub fn submit_request(&self, op: &str, params_json: &str) -> Result<String, SubmitError> {
        self.prepare_submit(op, params_json)?.send()
    }

    /// Validate an ask and take what sending it needs, so the send itself
    /// can run with the warden lock released ([`submit_request_locked`]).
    fn prepare_submit(&self, op: &str, params_json: &str) -> Result<PreparedSubmit, SubmitError> {
        let broker = self
            .broker
            .as_ref()
            .ok_or_else(|| SubmitError::new(SubmitError::NOT_PAIRED, "not paired (no relay)"))?;
        let invalid = |m: String| SubmitError::new(SubmitError::INVALID, m);
        let op = match op {
            "time.extend" => charter_proto::OpType::TimeExtend,
            "install.apk" => charter_proto::OpType::InstallApk,
            // Found while verifying C1 (review round 1, 2026-08-03): this arm
            // was simply missing, so MainActivity's `submitAppOpenAsk` (via
            // `CharterCore.submitRequest("app.open", …)`) always failed with
            // "unsupported op" — the REQUEST never left the phone at all, let
            // alone hit the grant-verification gap the review found. Both
            // halves of the loop had to be broken for the button to look like
            // it did nothing.
            "app.open" => charter_proto::OpType::AppOpen,
            other => return Err(invalid(format!("unsupported op: {other}"))),
        };
        let params: serde_json::Value =
            serde_json::from_str(params_json).map_err(|e| invalid(format!("bad params: {e}")))?;
        // Fail-closed on malformed request params (the broker only shape-checks
        // that params is an object; validate the typed contract here).
        if op == charter_proto::OpType::InstallApk {
            let p: charter_proto::params::InstallApkRequestParams =
                serde_json::from_value(params.clone())
                    .map_err(|e| invalid(format!("bad install.apk params: {e}")))?;
            p.validate().map_err(|e| invalid(format!("{e:?}")))?;
        }
        if op == charter_proto::OpType::AppOpen {
            let p: charter_proto::AppOpenRequestParams = serde_json::from_value(params.clone())
                .map_err(|e| invalid(format!("bad app.open params: {e}")))?;
            p.validate().map_err(|e| invalid(format!("{e:?}")))?;
        }
        Ok(PreparedSubmit {
            broker: broker.clone(),
            rt: self.rt.clone(),
            op,
            params,
        })
    }

    /// Newest-first request records (the child/UI surface).
    pub fn list_requests(&self, limit: usize) -> Vec<RequestRecord> {
        match &self.broker {
            Some(b) => b.list(limit),
            None => Vec::new(),
        }
    }

    /// Records for one reqId ("" = all).
    pub fn query_status(&self, req_id: &str) -> Vec<RequestRecord> {
        match &self.broker {
            Some(b) => b.status(req_id),
            None => Vec::new(),
        }
    }

    /// Cancel a Pending ask; true iff it was Pending.
    pub fn cancel_request(&self, req_id: &str) -> bool {
        match &self.broker {
            Some(b) => b.cancel(req_id),
            None => false,
        }
    }

    /// Test seam: wire BOTH relay halves (STATUS facade + broker) over an
    /// in-memory relay whose clones share one store.
    #[cfg(any(test, feature = "mock"))]
    #[allow(dead_code)] // test seam: callers live under cfg(test)
    pub fn wire_test_relay<R>(&mut self, mock: R) -> Result<(), String>
    where
        R: charter_sys::relay::RelayTransport + Send + Sync + Clone + 'static,
    {
        let guardian = self.guardian.ok_or("pair first")?;
        let machine_sk = self
            .machine_sk
            .as_deref()
            .copied()
            .ok_or("machine key unavailable")?;
        self.relay = Some(std::sync::Arc::new(
            crate::relay::BlockingRelay::new(
                mock.clone(),
                machine_sk,
                guardian,
                self.relays.clone(),
            )?
            .with_outbox(&self.base)
            .with_local_sink(self.link.as_ref().map(|l| l.sink())),
        ));
        self.owing = vec![std::sync::Arc::new(mock.clone())];
        self.broker = Some(self.build_broker(Box::new(mock))?);
        Ok(())
    }

    /// Test seam: start a local link whose ingest reaches back into `home`,
    /// then wire both relay halves over `mock` with the link's sink attached
    /// (what `rebuild_relay` does in a real-relay build). The warden must be
    /// moved into `home` before any wrap arrives.
    #[cfg(any(test, feature = "mock"))]
    #[allow(dead_code)] // test seam: callers live under cfg(test)
    pub fn wire_test_relay_with_link<R>(
        &mut self,
        mock: R,
        home: crate::link::WardenHome,
    ) -> Result<(), String>
    where
        R: charter_sys::relay::RelayTransport + Send + Sync + Clone + 'static,
    {
        self.link_home = home;
        // The test carrier listens on 127.0.0.1.
        self.link_allow_loopback = true;
        self.start_link();
        if self.link.is_none() {
            return Err("link did not start".into());
        }
        self.wire_test_relay(mock)
    }

    /// Test seam: inject a relay facade and select the LEGACY direct-ingest
    /// path (no broker) — tests of the broker path use [`Warden::wire_test_relay`].
    #[cfg(any(test, feature = "mock"))]
    #[allow(dead_code)] // a test seam: callers live under cfg(test)
    pub fn inject_relay(&mut self, relay: std::sync::Arc<dyn WardenRelay>) {
        self.relay = Some(relay);
        self.broker = None;
    }

    /// Degraded mode (M6): try the machine key again, and on success bring the
    /// transport up. A no-op once a key is loaded. Called at the top of each
    /// slow poll, so a transient failure (an EIO at boot) heals itself without
    /// waiting for the process to restart, and a permanent one (a key owned
    /// by another uid) keeps saying so without ever stopping enforcement.
    pub fn retry_machine_key(&mut self) {
        if self.machine_sk.is_some() {
            return;
        }
        let (signer, machine_sk, key_error) = load_machine_key(&self.base);
        self.key_error = key_error;
        if machine_sk.is_some() {
            self.signer = signer;
            self.machine_sk = machine_sk;
            self.rebuild_relay();
        }
    }

    /// True while the warden runs without a machine key (M6).
    pub fn transport_unavailable(&self) -> bool {
        self.machine_sk.is_none()
    }

    /// The pairing record failed to READ at init (F2): try it again, and on
    /// success take it up exactly as init would have. A no-op once it has
    /// been read. Called at the top of each slow poll, beside
    /// [`Warden::retry_machine_key`], so a transient EIO heals itself while a
    /// permanent one keeps the device locked down rather than released.
    pub fn retry_pairing(&mut self) {
        if self.pairing_error.is_none() {
            return;
        }
        match load_pairing(&self.pairing) {
            Ok((guardian, subject, relays, paired_at)) => {
                self.guardian = guardian;
                self.subject = subject;
                self.relays = relays;
                self.battery_settings = load_battery(&self.pairing);
                self.paired_at = paired_at;
                self.pairing_error = None;
                self.rebuild_relay();
            }
            Err(e) => self.pairing_error = Some(e),
        }
    }

    /// `Err` while the pairing record will not read (N1). With no subject
    /// every per-ward read would answer "none", which Kotlin applies as "lift
    /// it"; an error sends it down the degraded, suspend-only path instead.
    pub fn require_readable_pairing(&self) -> Result<(), String> {
        match &self.pairing_error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Paired, as far as enforcement is concerned: a pinned guardian, OR a
    /// pairing record that exists but will not read (F2). The second must
    /// hold the device exactly as the first does, never release it.
    fn is_paired(&self) -> bool {
        self.guardian.is_some() || self.pairing_error.is_some()
    }

    /// Refuse a pairing change while the existing record cannot be read: a
    /// fresh pin over an unreadable one would hand the device to whoever
    /// scanned first (F2).
    fn refuse_while_pairing_unreadable(&self) -> Result<(), String> {
        match self.pairing_error {
            Some(_) => Err(
                "This device's pairing can't be read right now, so it can't be paired again. \
                 Restart Kintrinsic; if that doesn't help, ask your guardian."
                    .into(),
            ),
            None => Ok(()),
        }
    }

    pub fn machine_pubkey_hex(&self) -> String {
        self.signer.pubkey().to_hex()
    }

    /// Machine pubkey grouped 8×8 for the pairing display (device_code.rs:47-53).
    pub fn device_code(&self) -> String {
        let hex = self.machine_pubkey_hex();
        hex.as_bytes()
            .chunks(8)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn init_result(&self) -> dto::InitResult {
        dto::InitResult {
            machine_pubkey: self.machine_pubkey_hex(),
            paired: self.is_paired(),
            guardian: self.guardian.map(|g| g.to_hex()),
            subject: self.subject.map(|s| s.to_hex()),
            enforce_mode: self.mode.as_str().into(),
            transport_unavailable: self.transport_unavailable(),
            key_error: self.key_error.clone(),
            pairing_unreadable: self.pairing_error.is_some(),
        }
    }

    pub fn pairing_state(&self) -> dto::PairingState {
        dto::PairingState {
            paired: self.is_paired(),
            pairing_unreadable: self.pairing_error.is_some(),
            guardian_short: self.guardian.map(|g| g.to_hex()[..8].to_string()),
            guardian: self.guardian.map(|g| g.to_hex()),
            subject: self.subject.map(|s| s.to_hex()),
            relays: self.relays.clone(),
            battery: self.battery_settings.clone(),
        }
    }

    /// Apply an offline, guardian-signed relay change without re-pairing.
    pub fn update_relays(&mut self, code: &str, now: u64) -> Result<dto::PairingState, String> {
        self.require_readable_pairing()?;
        let json = self
            .pairing
            .load()
            .map_err(|e| format!("read pairing: {e:?}"))?
            .ok_or("Pair this device first.")?;
        let mut pairing: Pairing =
            serde_json::from_str(&json).map_err(|_| "Pairing cannot be read.")?;
        charter_transport::relay_config::apply_signed_config(&mut pairing, code, now)?;
        let json = serde_json::to_string_pretty(&pairing).map_err(|e| e.to_string())?;
        self.pairing
            .save(&json)
            .map_err(|e| format!("save relay change: {e:?}"))?;
        self.battery_settings = pairing.battery;
        self.relays = pairing.relays;
        self.last_status = None;
        self.rebuild_relay();
        Ok(self.pairing_state())
    }

    /// The REAL pairing: pin the guardian from the `bunker://` link the parent
    /// pastes from MyCharter (pin_from_connect — percent-decode fix included,
    /// §5.1). The sole ward's subject defaults to the machine key itself: the
    /// deployed PWA emits subject-absent clauses (Stage-0 children carry no
    /// pubkey) and the device routes them to its sole ward, so any stable key
    /// works — the machine key needs no extra setup step. Pin once: refuse to
    /// silently re-point an existing pairing to a different guardian.
    pub fn pair(&mut self, bunker_uri: &str, now: u64) -> Result<dto::PairingState, String> {
        self.refuse_while_pairing_unreadable()?;
        // Degraded (M6): the machine pubkey is the zero placeholder, and a
        // pairing pinned to it could never be honoured. Refuse, and say why.
        if self.machine_sk.is_none() {
            return Err(
                "This device's identity key can't be read, so it can't be paired right now. \
                 Restart Kintrinsic; if that doesn't help, it needs to be set up again."
                    .into(),
            );
        }
        let machine = self.signer.pubkey();
        let subject = self.subject.unwrap_or(machine);
        let pairing = pin_from_connect(bunker_uri.trim(), machine, subject, now)
            .map_err(|e| pairing_error_text(&e).to_string())?;
        if let Some(existing) = self.guardian {
            if existing != pairing.guardian_pubkey {
                return Err("already paired to a different guardian".into());
            }
            // A guardian pubkey is public. Reusing it in an unsigned link
            // must not let a ward redirect transport or reset replay floors.
            return Err("Already paired. Change relays from About this device using a code signed by your guardian.".into());
        }
        let json = serde_json::to_string_pretty(&pairing)
            .map_err(|e| format!("serialize pairing: {e}"))?;
        self.pairing
            .save(&json)
            .map_err(|e| format!("persist pairing: {e:?}"))?;
        self.guardian = Some(pairing.guardian_pubkey);
        self.subject = Some(pairing.subject_pubkey);
        self.battery_settings = pairing.battery;
        self.relays = pairing.relays;
        self.paired_at = pairing.paired_at;
        // QR onboarding: a `token` param in the scanned URI is echoed on
        // STATUS for a short window so the guardian app can bind this machine
        // without anyone typing the device code. Survives a restart (file).
        self.pair_token = extract_token(bunker_uri).map(|t| {
            let expires = now + PAIR_TOKEN_WINDOW_SECS;
            save_pair_token(&self.base, &t, expires);
            (t, expires)
        });
        self.rebuild_relay();
        Ok(self.pairing_state())
    }

    /// Establish the guardian + sole ward directly (onboarding/test path; no
    /// relays, so no polling — [`Warden::pair`] is the production route). Pin
    /// once: refuse to silently re-point an existing pairing to a new guardian.
    pub fn set_pairing(&mut self, guardian_hex: &str, subject_hex: &str) -> Result<(), String> {
        self.refuse_while_pairing_unreadable()?;
        if self.machine_sk.is_none() {
            return Err("machine key unavailable".into());
        }
        let guardian =
            PubKey::from_hex(guardian_hex).map_err(|_| "bad guardian hex".to_string())?;
        let subject = PubKey::from_hex(subject_hex).map_err(|_| "bad subject hex".to_string())?;
        if let Some(existing) = self.guardian {
            if existing != guardian {
                return Err("already paired to a different guardian".into());
            }
        }
        let pairing = Pairing {
            guardian_pubkey: guardian,
            relays: Vec::new(),
            machine: self.signer.pubkey(),
            subject_pubkey: subject,
            audit_transparency: false,
            paired_at: 0,
            relays_updated_at: Some(0),
            battery: None,
        };
        let json = serde_json::to_string_pretty(&pairing).map_err(|e| format!("serialize: {e}"))?;
        self.pairing
            .save(&json)
            .map_err(|e| format!("persist pairing: {e:?}"))?;
        self.guardian = Some(guardian);
        self.subject = Some(subject);
        self.relays = Vec::new();
        self.battery_settings = None;
        // Test/onboarding-only path (no `now` param) — matches the paired_at:
        // 0 already persisted above; 0 disables the release-staleness guard
        // for this pairing, which is fine off the production `pair()` route.
        self.paired_at = 0;
        Ok(())
    }

    /// One slow-tick network round, split into lock-scoped phases so the
    /// network IO never runs under the global warden lock (a wedged relay
    /// costs a poll, never an enforcement tick): [`Warden::poll_prepare`] →
    /// (network) → [`Warden::poll_absorb`] → (network) →
    /// [`Warden::mark_status_emitted`]. [`poll_once_locked`] orchestrates.
    ///
    /// Grants/requests join when the broker lands (next increment).
    #[allow(clippy::type_complexity)]
    fn poll_prepare(
        &self,
        now: u64,
    ) -> Result<
        (
            std::sync::Arc<dyn WardenRelay>,
            u64,
            Option<std::sync::Arc<AndroidBroker>>,
            std::sync::Arc<tokio::runtime::Runtime>,
        ),
        String,
    > {
        match &self.relay {
            Some(r) => Ok((
                r.clone(),
                charter_transport::nip59::poll_since(now, self.last_ok_poll),
                self.broker.clone(),
                self.rt.clone(),
            )),
            None => Err(if let Some(e) = &self.key_error {
                // Degraded (M6): still enforcing, but nothing can be sent or
                // received until the key loads.
                e.clone()
            } else if self.guardian.is_none() {
                "not paired".into()
            } else {
                "no relays pinned".into()
            }),
        }
    }

    /// Mirror the sole ward's clauses into the machine-wide store the broker's
    /// `time_extend_eod` reads (the Linux single-ward layout) — rollback-safe
    /// (`put_clause` keeps the monotonic issuedAt floor).
    fn mirror_ward_clauses(&self) {
        let Some(subject) = self.subject else { return };
        // The readable ones: an unreadable kind is simply not mirrored.
        let Ok(found) = self.child_clauses.clauses_for(&subject.to_hex()) else {
            return;
        };
        for (kind, json) in found.clauses {
            let issued_at = serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| v.get("issuedAt").and_then(|x| x.as_u64()))
                .unwrap_or(0);
            let _ = self.machine_clauses.put_clause(kind, issued_at, &json);
        }
    }

    /// Ingest polled clauses (cursor = `now − 2d`, self-healing + idempotent —
    /// the per-(subject,kind) issuedAt floor makes re-delivery a no-op), then
    /// hand back the STATUS payload to publish, if one is due (change-or-60s
    /// throttle, I19).
    fn poll_absorb(
        &mut self,
        received: Vec<charter_transport::transport::ReceivedClause>,
        now: u64,
    ) -> (u32, u32, Option<StatusPayload>) {
        let mut seen = 0;
        let mut accepted = 0;
        // Oldest first: a relay serves newest first, and each slot keeps only
        // the latest, so this files every clause in the order issued.
        let mut received = received;
        received.sort_by_key(|rc| {
            ClausePayload::from_json(&rc.clause.content)
                .map(|p| p.issued_at)
                .unwrap_or(u64::MAX)
        });
        for rc in received {
            seen += 1;
            if self.ingest_clause_event(&rc.clause, now).accepted {
                accepted += 1;
            }
        }
        let mut due = self
            .build_status(now)
            .map(|mut status| {
                // The clock went backwards since the last emit: say from
                // where, so the guardian takes this lower-`ts` status as
                // current (the shared rule — Linux stamps it identically).
                status.clock_stepped_back_from =
                    charter_spine::status_emit::clock_stepped_back_from(
                        self.last_status.as_ref(),
                        status.ts,
                        self.status_step_undelivered,
                    );
                status
            })
            .filter(|status| {
                charter_spine::status_emit::should_emit_status(
                    self.last_status.as_ref(),
                    status,
                    STATUS_HEARTBEAT_SECS,
                )
                    // adb opening or shutting is news the guardian is
                    // waiting on (they have just flipped the toggle), and it
                    // changes only when the restriction does: no churn.
                    || self
                        .last_status
                        .as_ref()
                        .is_some_and(|last| last.debugging_open != status.debugging_open)
                    // The named time in force (§Times) changes only at a window
                    // boundary or when a pool starts or ends, so the guardian's
                    // "Now" card is not left naming the wrong time for a
                    // heartbeat. Core's throttle compares lock state only.
                    || self
                        .last_status
                        .as_ref()
                        .is_some_and(|last| last.active_time != status.active_time)
                    // A screen-lock reset's outcome, or the lock's own state,
                    // is what a guardian standing over "Reset screen lock"
                    // is waiting to see; each changes only on an event.
                    // The device's own problem reports change only when the
                    // problem starts or ends.
                    || self.last_status.as_ref().is_some_and(|last| {
                        last.usage_access_off != status.usage_access_off
                            || last.unreadable_clauses != status.unreadable_clauses
                            || last.ledger_unreadable != status.ledger_unreadable
                            || last.unenforceable_apps != status.unenforceable_apps
                    })
                    || self.last_status.as_ref().is_some_and(|last| {
                        last.screen_lock_secure != status.screen_lock_secure
                            || last.screen_lock_reset_ready != status.screen_lock_reset_ready
                            || last.screen_lock_reset_supported
                                != status.screen_lock_reset_supported
                            || last.screen_lock_resets != status.screen_lock_resets
                    })
            });
        // Only a status that is actually going out takes a number, stored
        // before it is published (a number spent on an emit that reaches no
        // relay is just a gap: the guardian needs order, not density).
        if let Some(status) = due.as_mut() {
            status.seq = Some(self.next_status_seq());
        }
        (seen, accepted, due)
    }

    /// Take the next STATUS `seq` and store it durably BEFORE the caller
    /// publishes it. A store that fails is logged and the value still used —
    /// withholding the STATUS would blind the guardian, which is worse; this
    /// run stays strictly increasing in memory, and a restart re-seeds from
    /// the higher of the stored value and the clock in milliseconds (charterd's
    /// `status_seq::next_durable`, same rule).
    fn next_status_seq(&mut self) -> u64 {
        let n = self.status_seq.advance();
        if let Err(e) = store_status_seq(&self.base, n) {
            eprintln!("charter: could not store the STATUS seq ({e}); publishing anyway");
        }
        n
    }

    fn mark_status_emitted(&mut self, status: StatusPayload) {
        // Delivered: any carried clock-step stamp has now reached a relay.
        self.status_step_undelivered = None;
        self.last_status = Some(status);
    }

    /// A due STATUS reached no relay: carry its clock-step stamp (if any) to
    /// the next attempt, so a failed publish cannot lose the only one.
    fn note_status_undelivered(&mut self, status: &StatusPayload) {
        if let Some(from) = status.clock_stepped_back_from {
            self.status_step_undelivered = Some(from);
        }
    }

    /// The cursor to keep across a restart: the last complete inbox read,
    /// or the oldest second a relay of either reader still owes when that
    /// is older (what is owed lives in memory). `None` before a complete
    /// read, and while the last one is ahead of `now`: made while the clock
    /// ran fast, it says nothing about what has been read.
    fn poll_stamp(&self, now: u64) -> Option<u64> {
        let last = self.last_ok_poll.filter(|&t| t <= now)?;
        let floor = self.owing.iter().filter_map(|r| r.owed_floor()).min();
        Some(floor.map_or(last, |f| f.min(last)))
    }

    /// This round's own inbox read (the broker's comes before it): a
    /// complete one moves the cursor; an incomplete or failed one leaves
    /// it, so the window is asked for again. What is kept across a restart
    /// is [`Self::poll_stamp`], written on every complete read and whenever
    /// it falls behind the cursor; with no stamp, none is kept.
    fn note_inbox_read(&mut self, now: u64, complete: bool) {
        if complete {
            self.last_ok_poll = Some(now);
        } else if self.last_ok_poll.is_some_and(|t| t > now) {
            self.last_ok_poll = None;
        }
        let kept = match self.poll_stamp(now) {
            Some(at) if complete || Some(at) != self.last_ok_poll => {
                store_poll_cursor(&self.base, at)
            }
            Some(_) => return,
            None => match std::fs::remove_file(poll_cursor_path(&self.base)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                r => r,
            },
        };
        if let Err(e) = kept {
            eprintln!("charter: could not store the poll cursor ({:?})", e.kind());
        }
    }

    /// Log the poll window's state when it changes: a window not read to the
    /// end, or seconds a relay could not serve in full, may hide a rule.
    fn note_poll_window(&mut self, incomplete: bool, flooded_seconds: u32) {
        let now = (incomplete, flooded_seconds);
        if now == self.poll_window_logged {
            return;
        }
        self.poll_window_logged = now;
        eprintln!(
            "charter: relay window {}; {flooded_seconds} flooded second(s) owed",
            if incomplete {
                "not read to the end"
            } else {
                "read"
            }
        );
    }

    /// One relay round's reachability, for STATUS `relayUnreachablePolls`:
    /// consecutive rounds that reached no relay, reset by one that did.
    fn note_relay_health(&mut self, unreachable: bool) {
        self.consecutive_unreachable = if unreachable {
            self.consecutive_unreachable.saturating_add(1)
        } else {
            0
        };
    }

    /// Set by Kotlin at init (the package's versionName). Empty is ignored,
    /// so a caller that has none cannot blank a name already known.
    pub fn set_app_version_name(&mut self, name: &str) {
        let name = name.trim();
        if !name.is_empty() {
            self.app_version_name = name.chars().take(64).collect();
        }
    }

    /// The ward's live STATUS payload, when enough state exists to report one.
    fn build_status(&self, now: u64) -> Option<StatusPayload> {
        let subject = self.subject?;
        let found = self.ward_clauses(&subject.to_hex()).ok()?;
        let clauses = &found.clauses;
        let (schedule, budget) = resolve_effective(&found, &self.ledger_tz);
        let source = if schedule.is_some() || budget.is_some() {
            PolicySource::Guardian
        } else {
            PolicySource::Unconstrained
        };
        let (usage, extension) = (self.usage.as_ref(), self.extension.as_ref());
        // The same verdict the tick enforces (§Times), so STATUS cannot say
        // "unlocked" for a span the tick locked (or the reverse) at a
        // named-time boundary.
        let times = times_from(clauses);
        // Before the first tick the ledgers are unloaded; report zeros rather
        // than skip — the heartbeat must beat even on an idle, fresh boot.
        let (used_today, verdict) = match (usage, extension) {
            (Some(u), Some(e)) => {
                let pooled = charter_spine::usage_pool::load_consolidated_from(
                    &self.child_clauses,
                    &subject.to_hex(),
                );
                let v = crate::times::assess(&crate::times::TimesInputs {
                    now: now as i64,
                    schedule: schedule.as_ref(),
                    budget: budget.as_ref(),
                    times: times.as_ref(),
                    usage: u,
                    extension: e,
                    consolidated: pooled.as_ref(),
                    stand_down: self.stand_down_now(now),
                });
                (u.used_today(now as i64), v)
            }
            _ => (
                0,
                crate::times::assess(&crate::times::TimesInputs {
                    now: now as i64,
                    schedule: schedule.as_ref(),
                    budget: budget.as_ref(),
                    times: times.as_ref(),
                    usage: &UsageLedger::new(&self.ledger_tz, self.ledger_week_start, now as i64),
                    extension: &ExtensionLedger::new(&self.ledger_tz, now as i64),
                    consolidated: None,
                    stand_down: self.stand_down_now(now),
                }),
            ),
        };
        let remaining = verdict.rem;
        let tz: chrono_tz::Tz = self.ledger_tz.parse().unwrap_or(chrono_tz::UTC);
        let mut status = charter_spine::status_emit::build_status(
            subject,
            self.signer.pubkey(),
            now,
            &remaining,
            used_today,
            None,
            charter_schedule::day_key(tz, now as i64),
            None,
            source,
        );
        // §Times: the named time in force (absent in Free time and when
        // locked), stamped here because `build_status` knows only the numbers.
        status.active_time = verdict.active_time.clone();
        // The union-rule input (B3): today's active-minutes journal, omitted
        // while empty rather than sent as an all-zero bitmap.
        if let Some(u) = self.usage.as_ref() {
            let m = u.minutes_today(now as i64);
            if !m.is_empty() {
                status.active_minutes_today = Some(m.to_b64url());
            }
            // The pooled budget's union input: the minutes that drained this
            // device's own budget (learning excluded), omitted while empty.
            let c = u.chargeable_minutes_today(now as i64);
            if !c.is_empty() {
                status.chargeable_minutes_today = Some(c.to_b64url());
            }
        }
        // Clauses refused as issued before this pairing, by the broker and by
        // this warden's own path: a run of them means the clock was wrong
        // when the device paired.
        let refused = self
            .broker
            .as_ref()
            .map_or(0, |b| b.pairing_floor_refusals() as usize)
            .saturating_add(self.floor_refused.len())
            .min(MAX_PAIRING_FLOOR_REFUSALS);
        status.pairing_floor_refusals = (refused > 0).then_some(refused as u32);
        // The onboarding echo — only within the post-pairing window.
        if let Some((token, expires)) = &self.pair_token {
            if now < *expires {
                status.pair_token = Some(token.clone());
            }
        }
        // Ride the device's app inventory so the guardian can pick apps by name.
        if !self.installed_apps.is_empty() {
            status.apps = Some(self.installed_apps.clone());
        }
        // Report our own version so the guardian can see update state (#44).
        if self.app_version_code > 0 {
            status.app_version_code = Some(self.app_version_code);
        }
        if !self.app_version_name.is_empty() {
            status.app_version_name = Some(self.app_version_name.clone());
        }
        // What the platform actually did with adb, not what was sent.
        status.debugging_open = self.debugging_open;
        // The screen lock as the platform reports it, and the outcome of each
        // recent guardian reset (absent until one is recorded). No PIN.
        status.screen_lock_secure = self.screen_lock_secure;
        status.screen_lock_reset_ready = self.screen_lock_reset_ready;
        status.screen_lock_reset_supported = self.screen_lock_reset_supported;
        status.screen_lock_resets = self
            .screen_lock
            .as_ref()
            .map(|l| l.outcomes())
            .filter(|v| !v.is_empty());
        // Relay health, charterd's two fields: each absent unless actually
        // true / non-zero ("absent is the ordinary state").
        status.relay_unreachable_polls =
            (self.consecutive_unreachable > 0).then_some(self.consecutive_unreachable);
        // An unreadable pairing (F2) rides the same flag. It cannot reach the
        // guardian while it lasts (no pairing, no relay), but it is true.
        status.transport_unavailable =
            (self.transport_unavailable() || self.pairing_error.is_some()).then_some(true);
        // …and, if our own update is stuck, WHY. Without this the phone retries
        // in silence and the guardian sees only an Update button that keeps
        // reappearing (two days lost, 2026-07-24..26).
        let health = self.install_health(now);
        if !health.is_empty() {
            status.update_health = serde_json::from_str(&health).ok();
        }
        self.stamp_device_problems(&mut status);
        // The account of the last window the guardian opened: they took the
        // lock off, so they get to see what came through it.
        if let Some(w) = &self.install_window {
            status.install_window = Some(w.clone());
        }
        // Per-bucket ("named time") progress, so the guardian's app can show
        // "Play: 22 of 60 used" instead of a blank. RAW meters — not
        // extra-adjusted — because this is the guardian's own account of what
        // was actually spent, unlike the ward's own view (which shows what
        // still binds after any grant she approved). Capped defensively at
        // MAX_STATUS_GROUPS, though a valid `buckets` clause can never
        // exceed it (mirrors charterd's STATUS group progress).
        if let (Some(body), Some(u)) = (self.buckets_clause(), self.usage.as_ref()) {
            status.groups = Some(
                body.buckets
                    .iter()
                    .take(charter_proto::MAX_STATUS_GROUPS)
                    .map(|b| charter_proto::GroupSpent {
                        id: b.id.clone(),
                        day_secs: u.app_bucket_today_secs(now as i64, &b.id),
                        week_secs: u.app_bucket_week_secs(now as i64, &b.id),
                    })
                    .collect(),
            );
        }
        // Out-of-hours use (spec 2026-08-03): the `alwaysavailable` clause
        // that opens a locked device only exists on Android, so this is the
        // ONE platform that ever stamps this — the mirror image of
        // `unrecognised_today_secs`, which is Linux-only (see that field's
        // own doc comment and `warden.rs`'s
        // `unrecognised_secs_and_user_installed_are_absent_from_android_status`
        // test). Absent while zero, same "absent, not a zero" posture as
        // every other STATUS meter on this surface.
        if let Some(u) = self.usage.as_ref() {
            let today = u.out_of_hours_today_secs();
            if today > 0 {
                status.out_of_hours_today_secs = Some(today);
            }
            let week = u.out_of_hours_week_secs();
            if week > 0 {
                status.out_of_hours_week_secs = Some(week);
            }
            let nights = u.out_of_hours_nights_week();
            if nights > 0 {
                status.out_of_hours_nights_week = Some(nights);
            }
        }
        // Boots this phone went through with no warden running (S1). Safe
        // mode leaves no other trace: nothing ran, so nothing was recorded,
        // and the phone comes back enforcing as though the holiday never
        // happened. This is the one line that says otherwise.
        status.enforcement_gap = self.enforcement_gap();
        Some(status)
    }

    pub fn set_enforce_mode(&mut self, mode: &str) {
        self.mode = EnforceMode::parse(mode);
    }

    /// The last emitted STATUS (test observability only).
    #[cfg(test)]
    pub fn last_status_for_tests(&self) -> Option<&charter_proto::StatusPayload> {
        self.last_status.as_ref()
    }

    /// Authenticate + store one CLAUSE event (the schedule/budget the guardian
    /// signed). Rollback-protected per (subject, kind) by the store (I7).
    pub fn ingest_clause(&mut self, event_json: &str, now: u64) -> dto::ClauseResult {
        let event: NostrEvent = match serde_json::from_str(event_json) {
            Ok(e) => e,
            Err(_) => {
                return dto::ClauseResult {
                    accepted: false,
                    kind: None,
                    subject: None,
                    reason: "malformed event json".into(),
                }
            }
        };
        self.ingest_clause_event(&event, now)
    }

    /// The shared verify+store path — fed by both the JNI test/onboarding entry
    /// (`ingest_clause`) and the relay poll (`poll_once`).
    fn ingest_clause_event(&mut self, event: &NostrEvent, now: u64) -> dto::ClauseResult {
        let reject = |reason: &str| dto::ClauseResult {
            accepted: false,
            kind: None,
            subject: None,
            reason: reason.into(),
        };

        let guardian = match self.guardian {
            Some(g) => g,
            None => return reject("not paired"),
        };
        if event.kind != CHARTER_DEVICE_CLAUSE {
            return reject("wrong event kind");
        }
        let payload = match ClausePayload::from_json(&event.content) {
            Ok(p) => p,
            Err(_) => return reject("malformed clause payload"),
        };
        // Absent subject routes to the sole ward (contract single-child rule).
        let subject = match payload.subject.or(self.subject) {
            Some(s) => s,
            None => return reject("no subject and no sole ward"),
        };
        let kind = payload.kind;
        let store_key = kind.store_key();
        let subject_hex = subject.to_hex();

        // A clause from an earlier pairing (the 30-day lookback can reach
        // one) must not configure this one: the broker's rule.
        if charter_verify::clause_predates_pairing(payload.issued_at, self.paired_at, now) {
            if self.floor_refused.len() < MAX_PAIRING_FLOOR_REFUSALS {
                self.floor_refused.insert(event.id);
            }
            return reject("issued before this pairing");
        }

        // Gifts go by id, not by the slot's issuedAt floor, as on the broker:
        // relays serve newest first, and the newer of two gifts would
        // otherwise shut out the older.
        if kind == charter_proto::ClauseKind::Gift {
            return self.ingest_gift(event, &guardian, &subject_hex, now);
        }

        // A floor we cannot read is not "no floor". Collapsing the `Err` into
        // `None` handed `verify_clause` nothing to compare against, so on a
        // transient read error a replayed OLDER clause verified and was
        // accepted. Refuse instead, as the shared broker does (ba34056, M7):
        // the guardian's clause is redelivered on the next poll, and a
        // refusal costs one round where an accepted rollback costs the rule.
        let prev = match self
            .child_clauses
            .highest_issued_at(&subject_hex, store_key)
        {
            Ok(p) => p,
            Err(_) => return reject("replay floor unreadable"),
        };

        match charter_verify::verify_clause(event, &guardian, kind, prev, now) {
            Ok(vc) => {
                let body_json = serde_json::to_string(vc.body()).unwrap_or_default();
                match self.child_clauses.put_child_clause(
                    &subject_hex,
                    store_key,
                    vc.issued_at(),
                    &body_json,
                ) {
                    Ok(true) => dto::ClauseResult {
                        accepted: true,
                        kind: Some(format!("{kind:?}")),
                        subject: Some(subject_hex),
                        reason: "stored".into(),
                    },
                    Ok(false) => reject("rollback (stale issuedAt)"),
                    Err(e) => reject(&format!("store error: {e:?}")),
                }
            }
            Err(e) => reject(&format!("verify failed: {e:?}")),
        }
    }

    /// A gift on this warden's own clause path: signed by the pinned
    /// guardian, admissible by the shared gift record (live, within the id
    /// retention, not retired), filed under its id, and put in the slot for
    /// a reader of the slot alone. An expired gift is refused.
    fn ingest_gift(
        &mut self,
        event: &NostrEvent,
        guardian: &PubKey,
        subject_hex: &str,
        now: u64,
    ) -> dto::ClauseResult {
        let reject = |reason: &str| dto::ClauseResult {
            accepted: false,
            kind: None,
            subject: None,
            reason: reason.into(),
        };
        let kind = charter_proto::ClauseKind::Gift;
        let vc = match charter_verify::verify_clause(event, guardian, kind, None, now) {
            Ok(vc) => vc,
            Err(e) => return reject(&format!("verify failed: {e:?}")),
        };
        let store = &self.child_clauses;
        match charter_spine::gifts::gift_admissible(store, subject_hex, vc.body(), now) {
            Ok(true) => {}
            Ok(false) => return reject("gift expired, retired or out of retention"),
            Err(e) => return reject(&format!("gift record unreadable: {e:?}")),
        }
        let filed =
            match charter_spine::gifts::record_pending_gift(store, subject_hex, vc.body(), now) {
                Ok(filed) => filed,
                Err(e) => return reject(&format!("store error: {e:?}")),
            };
        let body_json = serde_json::to_string(vc.body()).unwrap_or_default();
        match store.put_child_clause(subject_hex, kind.store_key(), vc.issued_at(), &body_json) {
            Ok(slotted) if filed || slotted => dto::ClauseResult {
                accepted: true,
                kind: Some(format!("{kind:?}")),
                subject: Some(subject_hex.to_string()),
                reason: "stored".into(),
            },
            Ok(_) => reject("gift already filed"),
            Err(e) => reject(&format!("store error: {e:?}")),
        }
    }

    /// One enforcement tick for the sole ward. Returns the decision the Kotlin
    /// service applies. Inert until a charter exists for the ward (I17).
    pub fn tick(
        &mut self,
        active_subject_hex: Option<&str>,
        screen_interactive: bool,
        now: i64,
        foreground_pkg: Option<&str>,
    ) -> Vec<dto::ChildDecision> {
        self.flush_screen_lock();
        // N1: a pairing record that exists but will not read is NOT "no
        // ward". The release below would unsuspend, unhide, drop the lock and
        // unpin the web filter. Hold instead: no decision at all, so Kotlin
        // re-asserts nothing and lifts nothing, and the device stays exactly
        // as it stood — the same posture as before the first pairing sync.
        // `pairing_error` is only ever set at init (and kept by a failed
        // retry), so there is no earlier decision this process to replay.
        // Nothing accrues meanwhile, which only ever errs towards less time.
        if self.pairing_error.is_some() {
            return Vec::new();
        }
        let subject = match self.subject {
            // No ward (never paired, or released): emit an explicit inert +
            // UNLOCKED decision so the Kotlin enforcer actively lifts every
            // restriction, unsuspends, and hides the lock. Returning empty here
            // would leave a just-released device stuck under its old DPM
            // restrictions forever (nothing would clear them).
            None => {
                return vec![dto::ChildDecision {
                    subject: None,
                    locked: false,
                    reason: "none".into(),
                    effects: Vec::new(),
                    remaining_secs: -1,
                    configured: false,
                    enforce_mode: self.mode.as_str().into(),
                    active_time: None,
                    active_label: None,
                    held: false,
                }]
            }
            Some(s) => s,
        };
        let subject_hex = subject.to_hex();

        // One unreadable kind no longer holds the whole ward: an unreadable
        // time clause fail-safes (locks) through the resolver, and every other
        // kind keeps working. Only a store that cannot be walked, or a
        // stand-down that cannot be read, holds (I22).
        let found = match self.ward_clauses(&subject_hex) {
            Ok(c) => c,
            Err(_) => return self.hold_decision(&subject_hex),
        };
        self.unreadable_kinds = found.unreadable.clone();
        let clauses = &found.clauses;
        let (schedule, budget) = resolve_effective(&found, &self.ledger_tz);
        // The stand-down is consulted BEFORE the inert early-return: a paired
        // ward with no time rules yet is still stoppable ("an unbounded
        // charter is capped too"). Going inert first while STATUS reported
        // "standdown" made the guardian's app claim a lock the phone never
        // enforced.
        let stand_down = self.stand_down_now(now as u64);
        // A valid `buckets` clause is its OWN liveness signal, exactly like
        // schedule/budget/stand-down: MyCharter signs only the dimensions that
        // actually changed, so "Play is an hour a day" with no schedule/budget
        // at all is a perfectly ordinary buckets-only charter — not a rare
        // edge case. Read ONCE here and reused below (the tz/week-start
        // precedence and the foreground-credit block) so one tick's decision
        // is internally consistent even if the clause store were to change
        // mid-tick.
        let buckets = self.buckets_clause();
        // Any enforceable clause is a charter, not only a time one: a family
        // that set only blocked apps, web rules or saved networks still needs
        // the Device Owner baseline, or the ward resets the phone, boots to
        // safe mode or adds a user round them.
        let stored: Vec<u16> = clauses
            .iter()
            .map(|(k, _)| *k)
            .chain(found.unreadable.iter().copied())
            .collect();
        let enforceable =
            any_enforceable(&stored) || schedule.is_some() || budget.is_some() || buckets.is_some();
        if !enforceable && stand_down.is_none() {
            // Inert: no charter for this ward — configured=false, so Kotlin
            // applies no restrictions (I17). Does NOT latch ever_configured.
            return vec![dto::ChildDecision {
                subject: Some(subject_hex),
                locked: false,
                reason: "none".into(),
                effects: Vec::new(),
                remaining_secs: -1,
                configured: false,
                enforce_mode: self.mode.as_str().into(),
                active_time: None,
                active_label: None,
                held: false,
            }];
        }
        // A charter exists for this ward — latch it so a later unreadable tick
        // keeps the install-lockdown up (I22). A stand-down alone does not
        // latch: it lapses by tonight, and the latch never lets go. A
        // buckets-only charter is a genuine, signed charter too (D3-equivalent:
        // "Play is an hour a day" and nothing else) — it latches exactly like
        // schedule/budget.
        if enforceable {
            self.latch_configured();
        }

        // Key the usage ledger's day/week keys — screen AND bucket meters
        // share the one ledger — on: the BUDGET clause's tz + weekStart (the
        // cap authority) when a budget clause is in force; else the BUCKETS
        // clause's own tz + weekStart, so a buckets-only family's chosen
        // weekStart is actually honoured instead of silently defaulting to
        // Monday; else the ordinary enforcement tz + Monday (fully
        // unconstrained, or schedule/budget with no buckets). Mirrors
        // charterd's `MultiChildEnforcer::tick_attributed` `usage_tz`
        // precedence exactly — see its comment for why budget wins on the
        // rare family that sets both differently. The SCHEDULE clause's own
        // window evaluation is untouched by this: `evaluate_grant_schedule`
        // reads the schedule's own embedded `tz` field directly, never this
        // ledger tz.
        let (tz, week_start) = match (budget.as_ref(), buckets.as_ref()) {
            (Some(b), _) => (b.tz.clone(), b.week_start.unwrap_or(WeekStart::Mon)),
            (None, Some(bk)) => (bk.tz.clone(), bk.week_start.unwrap_or(WeekStart::Mon)),
            (None, None) => (
                enforcement_tz_of(schedule.as_ref(), budget.as_ref())
                    .name()
                    .to_string(),
                WeekStart::Mon,
            ),
        };
        // A ledger that would not read is never written over. A fresh one
        // stands in for it, so the schedule, stand-down and app and web rules
        // decide as ever; only the budget and group limits, which live in the
        // ledger, are stood in for by the lock after a grace (below).
        let ledger_unreadable = self.load_ledgers(&tz, week_start, now);

        // Credit the interval on the PRIOR lock state, then decide.
        let elapsed = self.elapsed_since(now);
        // Without usage access the foreground cannot be read, so every lit
        // second counts as use: the meter must not stop because it was blinded.
        let activity = if self.enforcer.is_locked() || self.usage_access_locked {
            Activity::FrozenByCharter
        } else if screen_interactive
            && (active_subject_hex == Some(subject_hex.as_str()) || self.usage_access_off)
        {
            Activity::Active
        } else {
            Activity::Idle
        };
        // Time in a named time that does not count against the budget (the
        // default) charges neither the screen budget nor any bucket. The
        // interval being credited is the PRIOR tick's, so the PRIOR verdict
        // decides (`last_counts_against_budget`; `true` after a restart, the
        // strict direction).
        //
        // It is credited as NOTHING (an `Idle` credit, which still rolls the
        // day), not to the `Learning` bucket: every credited second, in any
        // bucket, marks the active-minutes journal, and that journal is both
        // what STATUS reports and what `budget::pooled_used` unions across
        // devices. Journalled minutes would charge the budget on every device
        // by the back door ("a time that does not count counts", spec §Times).
        // The Learning meter itself is read nowhere on Android, so nothing
        // but that journal was being fed. Fail direction: a use that is not
        // recorded can only under-count the pool, never wrongly lock.
        let counts = self.last_counts_against_budget;
        if let Some(u) = self.usage.as_mut() {
            u.credit(now, if counts { activity } else { Activity::Idle }, elapsed);
        }

        // The named-times bucket the foreground app belongs to, if any, is
        // credited ALONGSIDE the ordinary screen credit above — an hour of
        // Minecraft is an hour of screen time AND an hour of Play, so a
        // capped bucket never makes time free the way the learning bucket
        // does (mirrors `MultiChildEnforcer::tick_attributed`, Linux's twin).
        // Only while genuinely ACTIVE (screen interactive, this ward is the
        // foreground session, not frozen by a live lock) — the SAME single
        // foreground-package probe Kotlin already made for the screen credit;
        // no second probe. Fail-safe: no bucket clause, no match, or a
        // paused/malformed clause credits nothing (`bucket_for_app` already
        // fails safe on that internally). And, like the screen credit, nothing
        // in a time that does not count (§Times): the bucket's CAP still
        // applies there (`bucket_suspensions` is untouched), it just is not
        // spent by that time.
        //
        // Every visible app counts, not only the latest resumed one: a video in
        // picture-in-picture or one half of a split screen is still being
        // used, and its group is charged once however many of its apps show.
        if activity == Activity::Active && counts {
            if let Some(bk) = buckets.as_ref() {
                let ids: std::collections::BTreeSet<String> = foreground_pkg
                    .into_iter()
                    .chain(self.visible_pkgs.iter().map(String::as_str))
                    .filter_map(|pkg| charter_schedule::bucket_for_app(bk, pkg))
                    .map(|b| b.id.clone())
                    .collect();
                if let Some(u) = self.usage.as_mut() {
                    for id in ids {
                        u.credit_app_bucket(now, &id, elapsed);
                    }
                }
            }
        }

        let times = times_from(clauses);
        let known = crate::times::known_in(times.as_ref());
        // Is the schedule closed right now, by the TIMES evaluator? An unknown
        // tag is closed (the classic evaluator calls it open), so the routing
        // of a Free grant below keys off this, not off the classic status.
        let schedule_closed = schedule.as_ref().is_some_and(|s| {
            matches!(
                crate::times::timed_status(s, times.as_ref(), now),
                charter_schedule::TimedStatus::Locked { .. }
            )
        });

        // The broker-verified cross-device usage view (USAGE_SYNC, B3): the
        // budget draws down the POOLED spend; absent/stale → local-only.
        let pooled =
            charter_spine::usage_pool::load_consolidated_from(&self.child_clauses, &subject_hex);

        // Out-of-window, a granted extension burns wall-clock (the fail-open
        // fix: "+30m past curfew" must count down and re-lock, not freeze at
        // 30:00 until midnight). What burns is whatever the device is running
        // OFF this tick: Free's schedule pool while the schedule is closed
        // (an unknown tag included), or the named pool carrying it as that
        // time. Never both, and nothing while a window decides.
        //
        // The interval is charged BEFORE this tick's grants land, to the pool
        // that carried it: a grant is never charged for time before it
        // arrived. The part of the interval after a grant arrived is charged
        // below, once it has landed.
        let pre_burn = if elapsed > 0 {
            self.burn_interval(
                &schedule,
                &budget,
                &times,
                pooled.as_ref(),
                stand_down,
                now,
                elapsed,
            )
        } else {
            (false, None, 0)
        };

        // Drain verified time-extensions (broker enactor deposits) into the
        // ONE enforcing ledger — idempotent by reqId (I13). Newly-applied
        // minutes ride the decision as a Granted effect so the child hears
        // the yes even away from the lock screen. A per-group grant
        // (`bucket_id` set) credits that bucket's own pool; a typed grant
        // (`time_id` set, §Times) credits that time's own pool; the ordinary
        // whole-device routing credits the schedule/budget pool the enactor
        // decided on (mirrors charterd's drain, runtime.rs ~1467).
        let mut granted_minutes: u32 = 0;
        // Where usage stood as this tick's grants land: the floor a budget
        // grant is measured from (see [`apply_device`]).
        let used_now = self
            .usage
            .as_ref()
            .map(|u| (u.used_today(now), u.used_week(now)));
        // The earliest arrival among grants newly landed this tick.
        let mut landed_at: Option<i64> = None;
        {
            let pending: Vec<_> = self
                .inbox
                .lock()
                .map(|mut v| v.drain(..).collect())
                .unwrap_or_default();
            // A stand-in would lose them when it is dropped: they wait in
            // the inbox for the real ledger.
            let pending = if self.extension_stand_in {
                if let Ok(mut v) = self.inbox.lock() {
                    v.extend(pending);
                }
                Vec::new()
            } else {
                pending
            };
            if let Some(e) = self.extension.as_mut() {
                for p in pending {
                    match (&p.bucket_id, p.dim, &p.time_id) {
                        (Some(bucket_id), _, _) => {
                            if e.apply_bucket(p.at, &p.req_id, p.minutes, bucket_id) {
                                granted_minutes += p.minutes as u32;
                            }
                        }
                        (None, Some(dim), _) => {
                            if apply_device(e, used_now, p.at, &p.req_id, p.minutes, dim) {
                                granted_minutes += p.minutes as u32;
                                landed_at = Some(landed_at.map_or(p.at, |t| t.min(p.at)));
                            }
                        }
                        (None, None, Some(time_id)) => {
                            let landed = land_typed(
                                e,
                                used_now,
                                p.at,
                                &p.req_id,
                                p.minutes,
                                time_id,
                                &known,
                                schedule_closed,
                            );
                            if landed > 0 {
                                granted_minutes += landed;
                                landed_at = Some(landed_at.map_or(p.at, |t| t.min(p.at)));
                            }
                        }
                        // Malformed deposit (none set) — nothing to apply.
                        (None, None, None) => {}
                    }
                }
            }
        }

        // A gift the guardian gave without being asked rides the SAME pool as a
        // granted ask — to the enforcer they are the same thing, so the lock
        // math, the time-left readout and STATUS all need no new cases. Every
        // live gift is offered each tick until it is retired; the ledger's
        // idempotency (by the gift's own id) is what makes that apply exactly
        // once, and retiring it once that ledger is saved keeps it from
        // landing again after the ledger's day rolls.
        // Not into a stand-in: a fresh one each tick would give it again.
        let gifts = if self.extension_stand_in || self.extension.is_none() {
            Vec::new()
        } else {
            self.gifts_now(now as u64)
        };
        let mut offered_gifts: Vec<String> = Vec::new();
        for gift in gifts {
            let GiftNow {
                id: gift_id,
                gift_id: raw_gift_id,
                minutes,
                group_id,
                time: gift_time,
            } = gift;
            offered_gifts.push(raw_gift_id);
            // A named-times gift (`groupId` set, and the bucket still exists in
            // the ward's CURRENT `buckets` clause) tops up that bucket's own
            // pool. An unknown/deleted group — or no group at all — falls back
            // to the ordinary whole-device routing, exactly like a groupId-less
            // gift always has: "Mum gave me time and nothing happened" is the
            // one failure this must never produce (mirrors charterd's
            // `gift_route`). A bucket hit wins over `time`: a `time` riding on
            // a bucket-hit gift is ignored.
            let live_bucket = group_id.as_deref().filter(|gid| {
                buckets
                    .as_ref()
                    .is_some_and(|b| b.buckets.iter().any(|bk| bk.id == *gid))
            });
            if let Some(bucket_id) = live_bucket {
                if let Some(e) = self.extension.as_mut() {
                    if e.apply_bucket(now, &gift_id, minutes, bucket_id) {
                        granted_minutes += minutes as u32;
                    }
                }
            } else if let Some(time) = gift_time.as_deref() {
                // Typed (§Times): its own pool, and an unknown id enacts
                // nothing — NOT the groupId fallback above.
                if let Some(e) = self.extension.as_mut() {
                    granted_minutes += land_typed(
                        e,
                        used_now,
                        now,
                        &gift_id,
                        minutes,
                        time,
                        &known,
                        schedule_closed,
                    );
                }
            } else {
                // Route like the shade's ask does: minutes charged to the
                // budget pool while a CLOSED window is what's holding them out
                // would never unlock anything (M7).
                let dim = if schedule_closed {
                    charter_schedule::Dimension::Schedule
                } else {
                    charter_schedule::Dimension::Budget
                };
                if let Some(e) = self.extension.as_mut() {
                    if apply_device(e, used_now, now, &gift_id, minutes, dim) {
                        granted_minutes += minutes as u32;
                    }
                }
            }
        }

        // The span since the earliest grant arrived, inside this interval, is
        // charged to whatever runs now that it has landed, less what the pool
        // that ran before already paid: that pool is spent first, so only the
        // tail of the interval it did not cover is left to charge.
        if let Some(at) = landed_at {
            let since = (now - at.max(now - elapsed as i64)).max(0) as u64;
            let span = since.min(elapsed.saturating_sub(pre_burn.2));
            if span > 0 {
                let post = self.burn_interval(
                    &schedule,
                    &budget,
                    &times,
                    pooled.as_ref(),
                    stand_down,
                    now,
                    0,
                );
                if let Some(e) = self.extension.as_mut() {
                    if post.0 {
                        e.burn_schedule(now, span);
                    }
                    if let Some(id) = &post.1 {
                        e.burn_time(now, id, span);
                    }
                }
            }
        }

        // Ledgers were just ensured; if somehow absent, hold rather than panic.
        let (usage, extension) = match (self.usage.as_ref(), self.extension.as_ref()) {
            (Some(u), Some(e)) => (u, e),
            _ => return self.hold_decision(&subject_hex),
        };
        let verdict = crate::times::assess(&crate::times::TimesInputs {
            now,
            schedule: schedule.as_ref(),
            budget: budget.as_ref(),
            times: times.as_ref(),
            usage,
            extension,
            consolidated: pooled.as_ref(),
            stand_down,
        });
        let effs = self.enforcer.tick(&verdict.rem);
        let warn_ctx =
            WarnCtx::for_verdict(&verdict, schedule.as_ref(), times.as_ref(), extension, now);
        let active_label = verdict
            .active_time
            .as_deref()
            .map(|id| crate::times::label_of(times.as_ref(), Some(id)));
        self.last_counts_against_budget = verdict.counts_against_budget;

        self.persist_ledgers();
        // A gift is retired only once the ledger holding it is on disk: a
        // restart before then offers it again, and the ledger absorbs it.
        if !offered_gifts.is_empty() && self.extension_written.is_some() {
            for id in &offered_gifts {
                if let Err(e) = charter_spine::gifts::retire_gift(
                    &self.child_clauses,
                    &subject_hex,
                    id,
                    now as u64,
                ) {
                    eprintln!("charter: could not retire an applied gift ({e:?})");
                }
            }
        }
        self.last_tick_unix = Some(now);

        let mut decision = self.map_effects(subject_hex, effs, &warn_ctx);
        decision.active_time = verdict.active_time.clone();
        decision.active_label = active_label;
        if granted_minutes > 0 {
            decision.effects.push(dto::Effect::Granted {
                minutes: granted_minutes,
            });
        }
        if self.take_fresh_denial() {
            decision.effects.push(dto::Effect::Denied);
        }
        // An open FULL-scope break-glass window lifts the shade for its
        // duration — the ward's emergency valve outranks the schedule, and
        // the guardian already knows (audit spooled at activation). When it
        // expires the very next tick re-locks: nothing is forgiven, only
        // deferred.
        // Usage access off for the grace on a ward with a budget or groups:
        // the meter is blind, so the lock stands in for it until it is back.
        // Beneath the break-glass override below, which outranks it.
        let metered = budget.is_some() || buckets.is_some();
        let spent = self.spend_usage_access_grace(now);
        let blind = self.usage_access_off && metered && spent >= USAGE_ACCESS_GRACE_SECS;
        self.usage_access_locked = false;
        if blind && !decision.locked {
            decision.locked = true;
            decision.reason = USAGE_ACCESS_REASON.into();
            self.usage_access_locked = true;
        }
        // Likewise a budget or group limit whose ledger will not read, once
        // the grace is out.
        if ledger_unreadable
            && metered
            && !decision.locked
            && self
                .ledger_unreadable_since
                .is_some_and(|t| now - t >= LEDGER_GRACE_SECS)
        {
            decision.locked = true;
            decision.reason = LEDGER_UNREADABLE_REASON.into();
        }
        if self.break_glass_open(now as u64) {
            decision.locked = false;
            decision.reason = "breakglass".into();
            self.usage_access_locked = false;
        }

        // Out-of-hours (spec 2026-08-03): the device is locked, the
        // foreground app is one the family agreed is open at any hour, and
        // she is actually looking at it.
        //
        // Requires the elapsed interval to have been locked at BOTH ends —
        // `activity == Activity::FrozenByCharter` (the PRIOR state, checked
        // near the top of this function, ~1815, the same basis `used_today_secs`
        // was just credited on) AND `decision.locked` (the state after THIS
        // tick's `self.enforcer.tick()` decided). On an ordinary tick where
        // the device was already locked, the two agree and this is a
        // no-op distinction. On the unlocked→locked TRANSITION tick (a
        // schedule window closing, a budget exhausting, an extension
        // expiring), they disagree: `activity` was Active, so `elapsed`
        // already went to the budget above, and crediting it here too would
        // double-count the same seconds — worse, it could flip
        // `out_of_hours_nights_week` from 0 to 1 for a ward who stopped the
        // instant the lock landed, fabricating a night that never happened.
        // Requiring both ends makes a transition tick belong to the budget
        // and never to this counter, matching the attribution basis the
        // budget already uses.
        //
        // Accepted consequence, not fixed: the REVERSE transition
        // (locked→unlocked, e.g. break-glass opening) credits that one
        // interval to NEITHER counter — a one-tick under-report, consistent
        // with the "a floor, not a total" precedent `unrecognised_today_secs`
        // already sets.
        //
        // `screen_interactive` is load-bearing, not a nicety. A sleep timer
        // stops the audio but leaves the app in the foreground, so counting
        // regardless of screen state would report eight hours for a
        // thirty-minute session and make the guardian's line useless in
        // exactly the case it exists for.
        //
        // `decision.locked` / `decision.reason` are used verbatim — the SAME
        // values this tick's decision reports, read AFTER the break-glass
        // override just above so an open break-glass window (which lifts the
        // shade) credits nothing here either. Deliberately not re-derived
        // from `self.enforcer` independently: `always_available_view` itself
        // gates on "schedule"/"budget" only, so a standdown or malformed lock
        // credits nothing regardless.
        if activity == Activity::FrozenByCharter && decision.locked && screen_interactive {
            if let Some(fg) = foreground_pkg {
                // Borrow order: resolve the open set into an OWNED
                // `Vec<String>` (`&self`) before touching `self.usage`
                // (`&mut self`) below.
                let open: Vec<String> = serde_json::from_str::<serde_json::Value>(
                    &self.always_available_view(now as u64, decision.locked, &decision.reason),
                )
                .ok()
                .and_then(|v| serde_json::from_value(v["open"].clone()).ok())
                .unwrap_or_default();
                if open.iter().any(|p| p == fg) {
                    if let Some(u) = self.usage.as_mut() {
                        u.mark_out_of_hours(elapsed);
                    }
                    // Persist again (deduped on content-equality by
                    // `persist_ledgers`) so this tick's credit reaches disk
                    // the same tick as every other ledger mutation above,
                    // rather than waiting for the next tick.
                    self.persist_ledgers();
                }
            }
        }

        vec![decision]
    }

    /// The `charterTimeLeft` view (I10: unknown → locked).
    pub fn time_left(&self, now: i64) -> dto::TimeLeftView {
        let subject = match self.subject {
            Some(s) => s,
            None => return dto::TimeLeftView::unknown(),
        };
        let found = match self.ward_clauses(&subject.to_hex()) {
            Ok(c) => c,
            Err(_) => return dto::TimeLeftView::unknown(),
        };
        let clauses = &found.clauses;
        let (schedule, budget) = resolve_effective(&found, &self.ledger_tz);
        // Same order as the tick: a standing stand-down means there IS a view
        // to report, even for a ward with no time rules. A valid `buckets`
        // clause is its own liveness signal too — tick()'s fourth condition,
        // carried over here after the round-1 review found this early-return
        // predated it: a buckets-only ward ("Play is an hour a day", nothing
        // else) rendered as `known: false` ("unmanaged/unknown") on the
        // mirror/widget even though it is a perfectly ordinary, signed
        // charter. `compute_remaining` below already tolerates
        // schedule/budget both being `None` (reports unbounded/unlocked at
        // the whole-device level, which is correct — spending a bucket never
        // locks the device), so admitting buckets-only wards past this gate
        // needs no other change.
        let stand_down = self.stand_down_now(now as u64);
        let buckets = self.buckets_clause();
        if schedule.is_none() && budget.is_none() && stand_down.is_none() && buckets.is_none() {
            return dto::TimeLeftView::unknown();
        }
        let (usage, extension) = match (self.usage.as_ref(), self.extension.as_ref()) {
            (Some(u), Some(e)) => (u, e),
            _ => return dto::TimeLeftView::unknown(),
        };
        let pooled = charter_spine::usage_pool::load_consolidated_from(
            &self.child_clauses,
            &subject.to_hex(),
        );
        // The same verdict the tick enforces (§Times): the classic
        // `compute_remaining` would run a tagged window as Free.
        let times = times_from(clauses);
        let verdict = crate::times::assess(&crate::times::TimesInputs {
            now,
            schedule: schedule.as_ref(),
            budget: budget.as_ref(),
            times: times.as_ref(),
            usage,
            extension,
            consolidated: pooled.as_ref(),
            stand_down,
        });
        let rem = verdict.rem;
        dto::TimeLeftView {
            known: true,
            locked: rem.locked,
            reason: reason_str(rem.reason),
            effective_secs: rem.effective_secs,
            schedule_secs: rem.schedule_secs,
            budget_secs: rem.budget_secs,
            extension_secs: rem.extension_secs,
            next_open_secs: rem.next_open_secs,
            active_time: verdict.active_time,
        }
    }

    /// The child-facing lock copy. tz-safe relative phrasing for v1 (the full
    /// clause-tz "back at 07:00 tomorrow" formatting lands with lock_info.rs).
    pub fn lock_info(&self, now: i64) -> dto::LockInfo {
        let tl = self.time_left(now);
        let dormant =
            charter_spine::enforcer_runtime::schedule_is_dormant(self.schedule_now().as_ref());
        let (title, come_back) = match tl.reason.as_str() {
            // A dormant device — off until a guardian opens it — locks as
            // "schedule" like any closed window, because the gift and ask
            // routing key off that reason and a fourth reason would send the
            // grant to the budget pool, which cannot open a schedule lock. The
            // WORDS differ: it has no allowed hours to be outside of, and no
            // "come back in …" to offer, so promising one would be a lie the
            // device can never make good on.
            "schedule" if dormant => {
                let (t, d) =
                    charter_spine::enforcer_runtime::lock_message_for(LockReason::Schedule, true);
                (t.to_string(), d.to_string())
            }
            "schedule" => (
                "Outside allowed hours".to_string(),
                tl.next_open_secs
                    .map(|s| format!("You can come back in {}.", humanize(s)))
                    .unwrap_or_default(),
            ),
            "budget" => ("Time's up for today".to_string(), String::new()),
            // The shared child-facing copy, verbatim (enforcer_runtime doc:
            // "never re-derived platform-side"). A stood-down ward once saw a
            // locked shade headlined "Unlocked" — this arm was missing.
            "standdown" => {
                let (t, d) = charter_spine::enforcer_runtime::lock_message_for(
                    LockReason::StandDown,
                    dormant,
                );
                (t.to_string(), d.to_string())
            }
            "malformed" => (
                "Locked — setup needs attention".to_string(),
                "Ask your guardian.".to_string(),
            ),
            "unknown" => (
                "Locked".to_string(),
                "Waiting to hear from your guardian.".to_string(),
            ),
            _ => ("Unlocked".to_string(), String::new()),
        };
        let used_line = self.used_line(now);
        // §Times: on a schedule that uses times the lock says what is NEXT
        // ("Locked until Learning time at 09:00"), and the ask offers a type.
        let mut title = title;
        let mut ask_times = Vec::new();
        let mut default_ask_time = None;
        if let Some((ctx, verdict)) = self.read_verdict(now) {
            if tl.locked && tl.reason == "schedule" && !dormant {
                if let (Some(sched), Some(status)) =
                    (ctx.schedule.as_ref(), verdict.status.as_ref())
                {
                    if let Some(t) =
                        crate::times::locked_title(sched, ctx.times.as_ref(), status, now)
                    {
                        title = t;
                    }
                }
            }
            if let Some(t) = ctx.times.as_ref().filter(|t| !t.times.is_empty()) {
                ask_times.push(dto::AskTime {
                    id: charter_proto::FREE_TIME_ID.to_string(),
                    label: crate::times::label_of(Some(t), None),
                });
                ask_times.extend(t.times.iter().map(|n| dto::AskTime {
                    id: n.id.clone(),
                    label: n.label.clone(),
                }));
                // Inside a window now (the device is budget-locked in it) the
                // window's own time; else the time whose window most recently
                // ended today, else the next one up today, else Free.
                let known = crate::times::known_in(Some(t));
                let id = match &verdict.status {
                    Some(charter_schedule::TimedStatus::Open { time, .. }) => time.clone(),
                    _ => ctx
                        .schedule
                        .as_ref()
                        .and_then(|s| charter_schedule::default_ask_time(s, &known, now)),
                };
                default_ask_time =
                    Some(id.unwrap_or_else(|| charter_proto::FREE_TIME_ID.to_string()));
            }
        }
        dto::LockInfo {
            locked: tl.locked,
            reason: tl.reason,
            title,
            come_back,
            used_line,
            dormant,
            ask_times,
            default_ask_time,
        }
    }

    // ---- internals --------------------------------------------------------

    fn used_line(&self, now: i64) -> String {
        match (self.usage.as_ref(), self.budget_now()) {
            (Some(u), Some(b)) => {
                let used = u.used_today(now);
                let cap = effective_daily_cap_secs(&b);
                // Sub-minute usage would render as raw seconds ("0s used
                // today") on the ward-facing lock screen — omit it below one
                // minute, matching the spine's lock_info wording (issue #41).
                match (cap, used >= 60) {
                    // Paused, or a body this build cannot read: the device
                    // allows NONE today, so say that rather than "up to 0s".
                    (Some(0), true) => {
                        format!("no screen time today — {} used", humanize(used as i64))
                    }
                    (Some(0), false) => "no screen time today".to_string(),
                    (Some(c), true) => format!(
                        "up to {} a day — {} used today",
                        humanize(c as i64),
                        humanize(used as i64)
                    ),
                    (Some(c), false) => format!("up to {} a day", humanize(c as i64)),
                    (None, true) => format!("{} used today", humanize(used as i64)),
                    (None, false) => String::new(),
                }
            }
            _ => String::new(),
        }
    }

    fn budget_now(&self) -> Option<GrantBudget> {
        let subject = self.subject?;
        let found = self.ward_clauses(&subject.to_hex()).ok()?;
        resolve_effective(&found, &self.ledger_tz).1
    }

    /// Which packages may keep playing through the lock, and how long is left.
    ///
    /// Returns `{"exempt":[…],"secsLeft":n|null}`. `exempt` is what the app gate
    /// subtracts from the suspend set; `secsLeft` is what the shade counts down
    /// under `grace`, because cutting out silently at minute 30 is the same
    /// surprise in a smaller box.
    ///
    /// Fails CLOSED at every turn (no clause, unparseable, unlocked, no audio):
    /// an empty exempt set is exactly the behaviour before this clause existed.
    pub fn listening_view(&mut self, now: u64, locked: bool, audio_playing: bool) -> String {
        const EMPTY: &str = r#"{"exempt":[],"secsLeft":null}"#;
        if !locked {
            // The spell is over; the next one starts its own clock.
            self.listening_lock_started = None;
            return EMPTY.to_string();
        }
        let started = *self.listening_lock_started.get_or_insert(now);
        let Some(subject) = self.subject else {
            return EMPTY.to_string();
        };
        let body = self
            .child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::Listening.store_key(),
            )
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_str::<charter_proto::ListeningBody>(&b).ok());
        let Some(body) = body else {
            return EMPTY.to_string();
        };

        let mut exempt: Vec<String> = Vec::new();
        let mut secs_left: Option<u64> = None;
        for pkg in &body.apps {
            match body.verdict(pkg, audio_playing, started, now) {
                charter_proto::ListeningVerdict::Stop => {}
                charter_proto::ListeningVerdict::Continue => exempt.push(pkg.clone()),
                charter_proto::ListeningVerdict::Grace { secs_left: s } => {
                    exempt.push(pkg.clone());
                    // The shortest remaining wins: they all began at the same
                    // lock, so this is simply "how long the listening has left".
                    secs_left = Some(secs_left.map_or(s, |cur: u64| cur.min(s)));
                }
            }
        }
        serde_json::json!({ "exempt": exempt, "secsLeft": secs_left }).to_string()
    }

    /// Which packages may be OPENED right now, though the device is locked.
    ///
    /// Returns `{"open":[…]}` — what the app gate subtracts from the lock
    /// posture, and what the shade offers as its Open row.
    ///
    /// Deliberately unlike [`Warden::listening_view`] in two ways. It takes
    /// `&self`: there is no first-sight instant to pin, because there is no
    /// grace running down — an entry's `untilUnix` is absolute and answers for
    /// itself. And it asks no question about audio: this clause is about
    /// STARTING something, not about letting one finish.
    ///
    /// Fails CLOSED at every turn (no clause, unparseable, unlocked, a lock
    /// reason that does not exempt): an empty set is exactly the behaviour
    /// before this clause existed.
    pub fn always_available_view(&self, now: u64, locked: bool, lock_reason: &str) -> String {
        const EMPTY: &str = r#"{"open":[]}"#;
        if !locked {
            return EMPTY.to_string();
        }
        let Some(body) = self.always_available_body() else {
            return EMPTY.to_string();
        };
        serde_json::json!({ "open": body.exempt_packages(lock_reason, now) }).to_string()
    }

    /// The stored `alwaysavailable` clause, or `None` when unpaired, absent,
    /// unreadable or unparseable. Every reader of it fails closed: it only ever
    /// loosens enforcement.
    fn always_available_body(&self) -> Option<charter_proto::AlwaysAvailableBody> {
        let subject = self.subject?;
        self.child_clauses
            .get_child_clause(
                &subject.to_hex(),
                charter_proto::ClauseKind::AlwaysAvailable.store_key(),
            )
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_str::<charter_proto::AlwaysAvailableBody>(&b).ok())
    }

    /// The always-available packages that stay runnable INSIDE a named time:
    /// live in the clause and something Free time would itself run (not
    /// blocked, not off Free's allowlist, not `hidden`). `alwaysavailable`
    /// "applies in every time and a named time cannot override it"
    /// (`docs/times-design.md` model item 4), but it never reaches past Free
    /// time's own outright block (`spec/contract.md`, Always available).
    ///
    /// Only reached with a named time running, i.e. an unlocked device. A
    /// stand-down locks the device and runs no time, so it removes these apps
    /// by design. Empty on any doubt (fail closed).
    fn always_available_in_time(&self, now: i64) -> Vec<String> {
        let Some(body) = self.always_available_body() else {
            return Vec::new();
        };
        let live = body.live_packages(now.max(0) as u64);
        if live.is_empty() {
            return Vec::new();
        }
        live.into_iter()
            .filter(|p| self.free_time_runs(now, p).unwrap_or(false))
            .collect()
    }

    fn schedule_now(&self) -> Option<GrantSchedule> {
        let subject = self.subject?;
        let found = self.ward_clauses(&subject.to_hex()).ok()?;
        resolve_effective(&found, &self.ledger_tz).0
    }

    /// The sole ward's schedule, budget and `times` clause, plus the verdict
    /// over them at `now` — the one assessment every reader shares. `None` when
    /// unpaired or the clause store will not read (callers then fall back to
    /// their own fail-safe, which for enforcement is a held tick).
    ///
    /// Before the first tick the ledgers are unloaded: fresh ones stand in, so
    /// a window still decides what time it is (pools are unknown until then).
    fn read_verdict(&self, now: i64) -> Option<(TimesCtx, crate::times::Verdict)> {
        self.read_verdict_checked(now).ok().flatten()
    }

    /// [`Warden::read_verdict`], keeping an unreadable clause store distinct
    /// from "unpaired" (F1): the ONE read of the store, so a caller that
    /// enforces cannot pass a readability gate and then be handed Free time by
    /// a second read that failed.
    fn read_verdict_checked(
        &self,
        now: i64,
    ) -> Result<Option<(TimesCtx, crate::times::Verdict)>, String> {
        let Some(subject) = self.subject else {
            return Ok(None);
        };
        let found = self
            .ward_clauses(&subject.to_hex())
            .map_err(|e| format!("clauses unreadable: {e:?}"))?;
        // The per-app and web policies are composed over the time running: one
        // that cannot be read must not hand them Free's alone.
        if found
            .unreadable
            .contains(&charter_proto::ClauseKind::Times.store_key())
        {
            return Err("times clause unreadable".into());
        }
        let ctx = TimesCtx::from_clauses(&found, &self.ledger_tz);
        let (tmp_u, tmp_e);
        let (usage, extension) = match (self.usage.as_ref(), self.extension.as_ref()) {
            (Some(u), Some(e)) => (u, e),
            _ => {
                tmp_u = UsageLedger::new(&self.ledger_tz, self.ledger_week_start, now);
                tmp_e = ExtensionLedger::new(&self.ledger_tz, now);
                (&tmp_u, &tmp_e)
            }
        };
        let pooled = charter_spine::usage_pool::load_consolidated_from(
            &self.child_clauses,
            &subject.to_hex(),
        );
        let verdict = crate::times::assess(&crate::times::TimesInputs {
            now,
            schedule: ctx.schedule.as_ref(),
            budget: ctx.budget.as_ref(),
            times: ctx.times.as_ref(),
            usage,
            extension,
            consolidated: pooled.as_ref(),
            stand_down: self.stand_down_now(now.max(0) as u64),
        });
        Ok(Some((ctx, verdict)))
    }

    /// The named time the device is running right now, if any, for composing
    /// the standing app and web policy over it.
    ///
    /// `Err` when the clause store will not read: not "Free time". A caller
    /// that enforces keeps what it last applied (apps) or fails closed (web)
    /// rather than composing against a guess.
    fn active_named_time(&self, now: i64) -> Result<Option<charter_proto::NamedTime>, String> {
        self.require_readable_pairing()?;
        // One read, `Err` on an unreadable store: never "Free time" (which
        // under an `onlyThese` time would open every app it withheld).
        Ok(self.read_verdict_checked(now)?.and_then(|(ctx, v)| {
            let id = v.active_time?;
            ctx.times?.times.into_iter().find(|n| n.id == id)
        }))
    }

    /// The sole ward's standing `apps` policy as ENFORCED at `now`: Free time's
    /// clause after holds, composed with the active named time if one is
    /// running (§Times). `None` when nothing applies.
    ///
    /// Free time's clause being absent or unreadable does not stop a named
    /// time composing: an empty blocklist stands in, so an `onlyThese` time
    /// still allowlists and an `everythingExcept` time's own bans still hold.
    fn composed_apps(
        &self,
        now: i64,
    ) -> Result<
        (
            Option<charter_proto::GrantApps>,
            Option<charter_proto::NamedTime>,
        ),
        String,
    > {
        let free = self.stored_apps_clause_checked()?;
        let named = self.active_named_time(now)?;
        let at = now.max(0) as u64;
        let composed = match (free, &named) {
            (None, None) => None,
            (Some(g), None) => Some(g.effective_at(at)),
            (g, Some(t)) => {
                let base =
                    g.map(|g| g.effective_at(at))
                        .unwrap_or_else(|| charter_proto::GrantApps {
                            v: charter_proto::APPS_VERSION,
                            posture: charter_proto::AppPosture::Blocklist,
                            blocked: Vec::new(),
                            allowed: Vec::new(),
                            paused: None,
                            holds: Vec::new(),
                            ask_first: Vec::new(),
                            hidden: Vec::new(),
                            issued_at: 0,
                        });
                Some(charter_proto::compose_apps(&base, t))
            }
        };
        Ok((composed, named))
    }

    /// Load the ledgers on first use. A snapshot that cannot be READ leaves
    /// its ledger unloaded, so the tick holds and the next one tries again:
    /// starting afresh would write an empty ledger over the real one. One that
    /// reads but will not decode is damaged for good: it is copied aside first
    /// (and held if even that fails), then a fresh ledger starts.
    fn ensure_ledgers(&mut self, tz: &str, week_start: WeekStart, now: i64) {
        if (self.usage.is_none() || self.extension.is_none())
            && !self.bind_ledgers(tz, week_start, now)
        {
            // Whose they are cannot be read: hold them unloaded, as for a
            // ledger that will not read.
            self.ledger_tz = tz.to_string();
            self.ledger_week_start = week_start;
            return;
        }
        if self.usage.is_none() {
            let loaded = self.usage_store.load_snapshot();
            if let Some(restored) = restore_ledger(&self.base, "usage.json", loaded, now, |s| {
                UsageLedger::from_snapshot(s)
            }) {
                let mut u = restored.unwrap_or_else(|| UsageLedger::new(tz, week_start, now));
                u.reconcile(tz, week_start, now);
                self.usage = Some(u);
            }
        } else if self.ledger_tz != tz || self.ledger_week_start != week_start {
            if let Some(u) = self.usage.as_mut() {
                u.reconcile(tz, week_start, now);
            }
        }
        // Usage of an unknown owner is kept only to the end of its day.
        if let Some(day) = self.usage_provisional_day.clone() {
            let zone: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::UTC);
            if self.usage.is_some() && charter_schedule::day_key(zone, now) != day {
                eprintln!(
                    "charter: the day of usage kept without an owner is over; starting afresh"
                );
                self.usage = Some(UsageLedger::new(tz, week_start, now));
                self.usage_written = None;
                self.usage_provisional_day = None;
                let _ = std::fs::remove_file(usage_provisional_path(&self.base));
            }
        }
        if self.extension.is_none() {
            let loaded = self.extension_store.load_snapshot();
            if let Some(restored) = restore_ledger(&self.base, "extension.json", loaded, now, |s| {
                ExtensionLedger::from_snapshot(s)
            }) {
                self.extension = Some(restored.unwrap_or_else(|| ExtensionLedger::new(tz, now)));
            }
        }
        // The extension ledger's day rolls on the same tz as the usage one: a
        // restored ledger, or a tz the guardian has since changed, is re-keyed
        // (today's grants kept, a past day's rolled off). A no-op when equal.
        if let Some(e) = self.extension.as_mut() {
            e.reconcile(tz, now);
        }
        self.ledger_tz = tz.to_string();
        self.ledger_week_start = week_start;
    }

    /// Which extension pool carries the device right now, by the ledgers as
    /// they stand, and charge it up to `elapsed`: `(Free's schedule pool runs,
    /// the named time's pool that runs, seconds actually charged)`.
    #[allow(clippy::too_many_arguments)]
    fn burn_interval(
        &mut self,
        schedule: &Option<GrantSchedule>,
        budget: &Option<GrantBudget>,
        times: &Option<charter_proto::GrantTimes>,
        pooled: Option<&charter_schedule::ConsolidatedUsage>,
        stand_down: Option<charter_schedule::enforcer::StandDown>,
        now: i64,
        elapsed: u64,
    ) -> (bool, Option<String>, u64) {
        let (Some(u), Some(e)) = (self.usage.as_ref(), self.extension.as_ref()) else {
            return (false, None, 0);
        };
        let v = crate::times::assess(&crate::times::TimesInputs {
            now,
            schedule: schedule.as_ref(),
            budget: budget.as_ref(),
            times: times.as_ref(),
            usage: u,
            extension: e,
            consolidated: pooled,
            stand_down,
        });
        let named = match v.run {
            crate::times::Run::NamedPool(id) => Some(id),
            _ => None,
        };
        let mut charged = 0;
        if elapsed > 0 {
            if let Some(e) = self.extension.as_mut() {
                if v.burn_schedule_pool {
                    let before = e.schedule_extra_secs(now);
                    e.burn_schedule(now, elapsed);
                    charged += before - e.schedule_extra_secs(now);
                }
                if let Some(id) = &named {
                    let before = e.time_extra_secs(now, id);
                    e.burn_time(now, id, elapsed);
                    charged += before.saturating_sub(e.time_extra_secs(now, id));
                }
            }
        }
        (v.burn_schedule_pool, named, charged)
    }

    /// Add the time usage access has been off since the last tick to today's
    /// total, by the ledger's day, and return the total. The grace is one
    /// per day however often access comes back, and survives a restart.
    fn spend_usage_access_grace(&mut self, now: i64) -> i64 {
        let tz: chrono_tz::Tz = self.ledger_tz.parse().unwrap_or(chrono_tz::UTC);
        let day = charter_schedule::day_key(tz, now);
        let before = self.usage_access_spent.clone();
        let rolled = self.usage_access_spent.0 != day;
        if rolled {
            self.usage_access_spent = (day, 0);
        }
        if self.usage_access_off {
            // A new day starts its grace at this tick, not before midnight.
            if let Some(t) = self.usage_access_seen_at.filter(|_| !rolled) {
                let dt = (now - t).clamp(0, MAX_TICK_ELAPSED_SECS);
                let spent = &mut self.usage_access_spent.1;
                *spent = (*spent + dt).min(USAGE_ACCESS_GRACE_SECS);
            }
            self.usage_access_seen_at = Some(now);
        } else {
            self.usage_access_seen_at = None;
        }
        // Written only when it moves (a day roll, or off-time inside the
        // grace), so at most a few times a day.
        if self.usage_access_spent != before && self.usage_access_spent.1 != 0 {
            save_usage_access_spent(&self.base, &self.usage_access_spent);
        }
        self.usage_access_spent.1
    }

    /// Load the ledgers for a tick; `true` while one is a stand-in. A stand-in
    /// from the last tick is dropped first, so the real one is read again. If
    /// reads still fail after [`LEDGER_MOVE_ASIDE_SECS`] the unreadable file
    /// is moved aside (never written over) and a fresh ledger starts; if even
    /// the move fails the stand-in, and the lock, stay.
    fn load_ledgers(&mut self, tz: &str, week_start: WeekStart, now: i64) -> bool {
        if self.usage_stand_in {
            self.usage = None;
            self.usage_stand_in = false;
        }
        if self.extension_stand_in {
            self.extension = None;
            self.extension_stand_in = false;
        }
        self.ensure_ledgers(tz, week_start, now);
        if self.usage.is_some() && self.extension.is_some() {
            self.ledger_unreadable_since = None;
            return false;
        }
        let since = *self.ledger_unreadable_since.get_or_insert(now);
        if now - since >= LEDGER_MOVE_ASIDE_SECS {
            // The owner record first: while it will not read, the ledgers are
            // not even tried, so one that would read must not go with it.
            let owner_unreadable = std::fs::read_to_string(ledger_owner_path(&self.base))
                .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound);
            let owner_clear = !owner_unreadable || {
                let moved = self.move_aside("ledger-owner", now);
                if moved {
                    self.ledger_owner_lost = true;
                    self.ensure_ledgers(tz, week_start, now);
                }
                moved
            };
            // Then only a ledger that still will not read.
            if owner_clear {
                for (missing, file) in [
                    (self.usage.is_none(), "usage.json"),
                    (self.extension.is_none(), "extension.json"),
                ] {
                    if missing {
                        self.move_aside(file, now);
                    }
                }
            }
            self.ensure_ledgers(tz, week_start, now);
            if self.usage.is_some() && self.extension.is_some() {
                self.ledger_unreadable_since = None;
                return false;
            }
        }
        if self.usage.is_none() {
            self.usage = Some(UsageLedger::new(tz, week_start, now));
            self.usage_stand_in = true;
        }
        if self.extension.is_none() {
            self.extension = Some(ExtensionLedger::new(tz, now));
            self.extension_stand_in = true;
        }
        true
    }

    /// Move an unreadable ledger file aside, never over; `true` once it is.
    fn move_aside(&self, file: &str, now: i64) -> bool {
        let from = self.base.join(file);
        let to = self.base.join(format!("{file}.unreadable-{now}"));
        match std::fs::rename(&from, &to) {
            Ok(()) => {
                eprintln!("charter: {file} still unreadable; moved aside");
                true
            }
            Err(e) => {
                eprintln!(
                    "charter: {file} still unreadable and could not be moved aside ({:?})",
                    e.kind()
                );
                false
            }
        }
    }

    /// This pairing's [`LedgerOwner`] record.
    fn ledger_owner(&self) -> String {
        format!(
            "{} {} {}",
            self.guardian
                .map_or_else(|| "-".to_string(), |g| g.to_hex()),
            self.subject.map_or_else(|| "-".to_string(), |s| s.to_hex()),
            self.paired_at
        )
    }

    /// Check the stored ledgers belong to this pairing before any is restored.
    /// No record (an install from before they were bound) adopts them; another
    /// pairing's are refused, and fresh ones start in their place (written
    /// over on the next save). `false` when the record cannot be read.
    fn bind_ledgers(&mut self, tz: &str, week_start: WeekStart, now: i64) -> bool {
        if self.ledger_bound {
            return true;
        }
        let path = ledger_owner_path(&self.base);
        let mine = self.ledger_owner();
        let stored = match std::fs::read_to_string(&path) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                eprintln!(
                    "charter: the ledger owner could not be read ({:?}); holding",
                    e.kind()
                );
                return false;
            }
        };
        if stored.is_none() && self.ledger_owner_lost {
            // Whose they are went with the owner record, and the ledgers do
            // not say. Extra time could be another pairing's gift, so it
            // starts afresh; usage only ever takes time away, so it is kept,
            // but only to the end of today.
            eprintln!(
                "charter: the ledger owner was lost; keeping today's usage, not the extra time"
            );
            if self.extension.is_none() {
                self.extension = Some(ExtensionLedger::new(tz, now));
                self.extension_written = None;
            }
            let zone: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::UTC);
            let day = charter_schedule::day_key(zone, now);
            if let Err(e) = std::fs::write(usage_provisional_path(&self.base), &day) {
                eprintln!(
                    "charter: could not record the kept usage's day ({:?})",
                    e.kind()
                );
            }
            self.usage_provisional_day = Some(day);
        }
        if stored.is_some_and(|s| s.trim() != mine) {
            eprintln!("charter: the stored ledgers belong to another pairing; starting afresh");
            if self.usage.is_none() {
                self.usage = Some(UsageLedger::new(tz, week_start, now));
            }
            if self.extension.is_none() {
                self.extension = Some(ExtensionLedger::new(tz, now));
            }
            self.usage_written = None;
            self.extension_written = None;
        }
        let tmp = path.with_extension("tmp");
        match std::fs::write(&tmp, &mine).and_then(|_| std::fs::rename(&tmp, &path)) {
            Ok(()) => {
                self.ledger_bound = true;
                self.ledger_owner_lost = false;
            }
            // Tried again on the next load; meanwhile these are this pairing's.
            Err(e) => eprintln!(
                "charter: could not record the ledger owner ({:?})",
                e.kind()
            ),
        }
        true
    }

    fn elapsed_since(&self, now: i64) -> u64 {
        match self.last_tick_unix {
            Some(prev) => (now - prev).clamp(0, MAX_TICK_ELAPSED_SECS) as u64,
            None => 0,
        }
    }

    /// Write the ledgers, but only where the bytes actually moved.
    ///
    /// The loop ticks a few times a second while the ward is on their phone and
    /// kept re-writing both snapshots every single time — including through the
    /// long stretches where there is provably nothing to record: a dark screen,
    /// a locked ward and an idle one all credit zero (`Activity::counts()` is
    /// false, so `credit_bucket` returns before touching a field), which means
    /// the snapshot it just serialised is byte-identical to the one already on
    /// disk. That was tens of thousands of pointless flash writes a day on a
    /// phone doing nothing, and flash writes cost both battery and wear.
    ///
    /// Comparing against what we last wrote is deliberately the *whole* rule —
    /// no timer, no coalescing window. A change is still written on the very
    /// tick it happens, so a kill -9 can never lose accrued time, and the ward
    /// can never gain minutes from a crash. The saving comes entirely from the
    /// writes that were never worth making.
    fn persist_ledgers(&mut self) {
        // A stand-in is never written: the file holds the real one.
        if let Some(u) = self.usage.as_ref().filter(|_| !self.usage_stand_in) {
            let snap = u.snapshot();
            if self.usage_written.as_deref() != Some(snap.as_str()) {
                if self.usage_store.save_snapshot(&snap).is_ok() {
                    self.usage_written = Some(snap);
                } else {
                    // A failed write must not be remembered as written, or the
                    // comparison would suppress every retry and the ledger
                    // would never reach the disk again.
                    self.usage_written = None;
                }
            }
        }
        if let Some(e) = self.extension.as_ref().filter(|_| !self.extension_stand_in) {
            let snap = e.snapshot();
            if self.extension_written.as_deref() != Some(snap.as_str()) {
                if self.extension_store.save_snapshot(&snap).is_ok() {
                    self.extension_written = Some(snap);
                } else {
                    self.extension_written = None;
                }
            }
        }
    }

    /// Stamp this device's own problem reports on STATUS, each absent in
    /// the ordinary state.
    fn stamp_device_problems(&self, status: &mut StatusPayload) {
        status.usage_access_off = self.usage_access_off.then_some(true);
        status.unreadable_clauses = (!self.unreadable_kinds.is_empty()).then(|| {
            self.unreadable_kinds
                .iter()
                .map(|k| kind_name(*k))
                .collect()
        });
        status.ledger_unreadable = (self.usage_stand_in || self.extension_stand_in).then_some(true);
        status.unenforceable_apps =
            (!self.unenforceable_apps.is_empty()).then(|| self.unenforceable_apps.clone());
    }

    /// The ward's clauses as every decision reads them: the readable ones plus
    /// the kinds that are present but unreadable, for the resolver to
    /// fail-safe. `Err` when the store cannot be walked at all, or when the
    /// stand-down cannot be read: whether its lock stands is unknowable, so
    /// the caller holds.
    fn ward_clauses(&self, subject_hex: &str) -> charter_sys::SysResult<ChildClauses> {
        let found = self.child_clauses.clauses_for(subject_hex)?;
        let sd = charter_proto::ClauseKind::StandDown.store_key();
        if found.unreadable.contains(&sd) {
            return Err(charter_sys::SysError::Io("stand-down unreadable".into()));
        }
        Ok(found)
    }

    /// Latch `ever_configured` and persist it, retrying a write that failed.
    fn latch_configured(&mut self) {
        if !self.ever_configured {
            self.ever_configured = true;
            self.ever_configured_saved = false;
        }
        if !self.ever_configured_saved {
            let path = ever_configured_path(&self.base);
            let tmp = path.with_extension("tmp");
            let ok = (|| -> std::io::Result<()> {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(b"1")?;
                f.sync_all()?;
                std::fs::rename(&tmp, &path)
            })()
            .is_ok();
            self.ever_configured_saved = ok;
        }
    }

    /// A tick that must not accrue or transition (store read / ledger failure):
    /// hold the current lock state, no edge effects, but PRESERVE the charter
    /// signal so the install-lockdown is not torn down (I22). A lock in force
    /// counts as that signal too: a stand-down alone does not latch
    /// `ever_configured`, and clearing the baseline under a held lock would let
    /// a store fault open the phone. Unlocked with no latch stays not configured
    /// (I17).
    fn hold_decision(&self, subject_hex: &str) -> Vec<dto::ChildDecision> {
        vec![dto::ChildDecision {
            subject: Some(subject_hex.to_string()),
            locked: self.enforcer.is_locked(),
            reason: if self.enforcer.is_locked() {
                "hold".into()
            } else {
                "none".into()
            },
            effects: Vec::new(),
            remaining_secs: 0,
            configured: self.ever_configured || self.enforcer.is_locked(),
            enforce_mode: self.mode.as_str().into(),
            active_time: None,
            active_label: None,
            held: true,
        }]
    }

    /// Suspend and lock are driven LEVEL-triggered by the Kotlin enforcer from
    /// `locked` + `enforce_mode` (not from edges), so this only surfaces the
    /// notification/audit effects. Audit always fires (the parent-side signal,
    /// I18/I19); warnings fire only in Enforce mode.
    fn map_effects(
        &self,
        subject_hex: String,
        effs: Vec<EnforcerEffect>,
        warn_ctx: &WarnCtx,
    ) -> dto::ChildDecision {
        let mut out = Vec::new();
        let mut locked = self.enforcer.is_locked();
        let mut reason = if locked {
            "hold".to_string()
        } else {
            "none".to_string()
        };
        let mut remaining_secs = -1i64;

        for e in effs {
            match e {
                EnforcerEffect::ShowLock(r) => reason = reason_str(Some(r)),
                EnforcerEffect::Warn(w) => {
                    if self.mode == EnforceMode::Enforce {
                        out.push(dto::Effect::Warn {
                            level: match w {
                                WarnLevel::Ten => "ten".into(),
                                WarnLevel::One => "one".into(),
                            },
                            time: warn_ctx.time.clone(),
                            then: warn_ctx.then.clone(),
                        });
                    }
                }
                EnforcerEffect::Audit(k) => out.push(dto::Effect::Audit {
                    outcome: audit_str(k),
                }),
                EnforcerEffect::TimeLeft(rem) => {
                    locked = rem.locked;
                    remaining_secs = rem.effective_secs;
                    reason = if rem.locked {
                        reason_str(rem.reason)
                    } else {
                        "none".into()
                    };
                }
                EnforcerEffect::Freeze(_) | EnforcerEffect::Thaw(_) | EnforcerEffect::HideLock => {}
            }
        }

        dto::ChildDecision {
            subject: Some(subject_hex),
            locked,
            reason,
            effects: out,
            remaining_secs,
            configured: true,
            enforce_mode: self.mode.as_str().into(),
            active_time: None,
            active_label: None,
            held: false,
        }
    }
}

/// The effective schedule + budget from the cached clauses, through the SHARED
/// resolver (`child_policy::resolve_effective`) rather than a replica of it, so
/// the two wardens cannot drift again (H3/G-4: the replica here went on reading
/// a present-but-unparseable budget as "no cap" after core had fixed it). A
/// schedule OR budget that is present but will not parse fail-SAFES: paused
/// (locks) for the schedule, paused at 0/0 for the budget. For a budget-only
/// ward the old reading meant nothing at all was enforced.
///
/// An unreadable schedule or budget slot takes the same fail-safe as one that
/// will not parse: the resolver is handed the unreadable kinds (see
/// [`Warden::ward_clauses`]), so one bad file locks only when it is a time
/// clause, and never costs the ward its other kinds.
///
/// A synthesised fail-safe carries no tz of its own when no readable sibling
/// names one (core's `UNRESOLVED_TZ`); it takes `fallback_tz`, the ledger's
/// current tz, so an unreadable body never re-keys the usage ledger onto a day
/// that is not the ward's (M2).
fn resolve_effective(
    found: &ChildClauses,
    fallback_tz: &str,
) -> (Option<GrantSchedule>, Option<GrantBudget>) {
    let policy = charter_spine::child_policy::resolve_effective(found, None, None);
    let (mut schedule, mut budget) = (policy.schedule, policy.budget);
    if let Some(s) = schedule.as_mut().filter(|s| s.tz.is_empty()) {
        s.tz = fallback_tz.to_string();
    }
    if let Some(b) = budget.as_mut().filter(|b| b.tz.is_empty()) {
        b.tz = fallback_tz.to_string();
    }
    (schedule, budget)
}

/// Build one named bucket's ward-facing view from its cap and this tick's
/// usage — mirrors charterd's `bucket_view` (`runtime.rs`) field-for-field so
/// the two platforms' mirror surfaces read identically. `day_used`/`week_used`
/// implicitly ride inside `spent` for the wall math; `day_used` alone is also
/// reported RAW (never extra-adjusted) as `used_seconds`, so "Play: 22 of 60
/// used" always shows what was actually spent. `spent` (the caller-supplied
/// [`charter_schedule::BucketSpent`]) is ALSO raw — `extra` is added onto the
/// CAP instead, so the remainders count down honestly through a granted
/// surplus rather than freezing.
///
/// M-4 (2026-08-03, hardware-proven): the previous shape subtracted `extra`
/// from `spent` before judging the caps, which saturates at zero for as long
/// as `spent < extra` — reading "still exactly at the base cap" for the
/// entire time the ward is spending the granted surplus ("15m of 15m left"
/// frozen through 18m24s of continuous play after a 30-minute gift on a spent
/// 15-minute bucket, even though enforcement correctly allowed the extra
/// time). Adding `extra` to the cap instead means `remaining` moves on every
/// tick from the moment the grant lands, reaching 0 only once the FULL
/// cap-plus-extra has actually been spent.
///
/// A paused set caps nothing: day fields read `0` (paired with
/// `capped: false`) and week fields read `-1`, the same "not set" sentinel
/// used everywhere else, so a week field is never misread as "the week is
/// used up" when nothing is actually capped. `used_seconds`/`day_used` still
/// shows whatever the meter last read — the LAST-KNOWN picture, not a live
/// one: `bucket_for_app` never attributes a tick to a paused bucket, so the
/// meter itself freezes rather than keeps counting while paused.
fn bucket_view(
    b: &charter_schedule::AppBucket,
    paused: bool,
    day_used: u64,
    spent: charter_schedule::BucketSpent,
    extra: u64,
) -> dto::BucketView {
    // Extras lift BOTH walls today by the SAME shared pool (one grant per
    // bucket, not per-axis — `ExtensionLedger::apply_bucket`), so both caps
    // grow by `extra` before the remainder is judged.
    let day_limit = b.daily_minutes.map(|m| u64::from(m) * 60 + extra);
    let week_limit = b.weekly_minutes.map(|m| u64::from(m) * 60 + extra);
    let week_remaining = week_limit.map(|lim| lim.saturating_sub(spent.week_secs));
    let binding_remaining = day_limit
        .map(|lim| lim.saturating_sub(spent.day_secs))
        .into_iter()
        .chain(week_remaining)
        .min()
        .unwrap_or(0);
    dto::BucketView {
        id: b.id.clone(),
        label: b.label.clone(),
        used_seconds: day_used,
        // The BINDING wall (whichever axis is tightest), not just the day
        // axis: a weekly-only bucket has no day limit at all, and showing the
        // day figure here would read "0m left / capped" while real
        // week-minutes remain (colliding with `limit_seconds == 0` meaning
        // "paused"). `day_limit.or(week_limit)` so a day-only bucket keeps
        // showing its day wall unchanged, and a weekly-only bucket shows its
        // real (week) wall instead of a phantom zero.
        limit_seconds: if paused {
            0
        } else {
            day_limit.or(week_limit).unwrap_or(0)
        },
        remaining_seconds: if paused { 0 } else { binding_remaining },
        week_limit_seconds: if paused {
            -1
        } else {
            week_limit.map(|s| s as i64).unwrap_or(-1)
        },
        week_remaining_seconds: if paused {
            -1
        } else {
            week_remaining.map(|s| s as i64).unwrap_or(-1)
        },
        spent: !paused && binding_remaining == 0,
        capped: !paused,
    }
}

fn reason_str(r: Option<LockReason>) -> String {
    match r {
        Some(LockReason::Schedule) => "schedule",
        Some(LockReason::Budget) => "budget",
        Some(LockReason::Malformed) => "malformed",
        Some(LockReason::StandDown) => "standdown",
        None => "none",
    }
    .into()
}

fn audit_str(k: AuditKind) -> String {
    match k {
        AuditKind::Locked => "locked",
        AuditKind::Thawed => "thawed",
    }
    .into()
}

/// Wrap a rendered plan with a short content-hash revision so Kotlin can apply
/// it idempotently (only re-program the VpnService when the plan changes).
pub(crate) fn wrap_plan(plan: &charter_webpolicy::DnsFilterPlan) -> String {
    let plan_json = serde_json::to_string(plan).unwrap_or_default();
    let digest = charter_crypto::sha256(plan_json.as_bytes());
    let revision = digest[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!("{{\"revision\":\"{revision}\",\"plan\":{plan_json}}}")
}

/// "1h 05m" / "45m" / "30s" — relative, tz-free.
fn humanize(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// Normie-facing text per rejection reason (in lockstep with the Linux
/// `charterd::pairing_setup::map_pairing_error` wording).
fn pairing_error_text(e: &PairingError) -> &'static str {
    match e {
        PairingError::NotBunkerUri => {
            "That's not a pairing link. In MyCharter, copy the link that starts with \"bunker://\"."
        }
        PairingError::BadGuardianPubkey => {
            "That pairing link looks corrupted. Copy it again from MyCharter."
        }
        PairingError::MissingRelays => {
            "That pairing link is missing a secure relay (wss://). Copy the whole link from MyCharter."
        }
        PairingError::NonCharterKind => {
            "That isn't a Charter pairing link. In MyCharter choose \"Pair Charter\", not a regular app."
        }
    }
}

/// How long a scanned pairing token keeps riding STATUS (QR onboarding).
///
/// Widened from 15 minutes to an hour (S2, 2026-08-07). The echo is no longer
/// only a convenience that saves someone typing a device code — it is now the
/// guardian app's PROOF that this machine was handed a pairing link by that
/// guardian, and the sole gate on the split-brain recovery. The recovery is
/// for the case where the guardian's app lost the pairing, so the guardian may
/// not look again for a while; a window that shuts in fifteen minutes closes
/// the recovery long before they notice they need it.
///
/// An hour is not a wider exposure: the token rides INSIDE the gift-wrap,
/// readable only by the guardian it was minted by, and it authorises nothing
/// on its own. Its worst case is that a guardian can adopt their own phone for
/// an hour instead of a quarter of one.
const PAIR_TOKEN_WINDOW_SECS: u64 = 60 * 60;

/// Pull the `token` query param out of a pairing URI (percent-decoded).
fn extract_token(bunker_uri: &str) -> Option<String> {
    let (_, query) = bunker_uri.split_once('?')?;
    for pair in query.split('&') {
        if let Some(("token", v)) = pair.split_once('=') {
            let v = charter_primitives::uri::percent_decode(v);
            if !v.is_empty() && v.len() <= 128 {
                return Some(v);
            }
        }
    }
    None
}

fn pair_token_path(base: &std::path::Path) -> PathBuf {
    base.join("pair_token.json")
}

fn save_pair_token(base: &std::path::Path, token: &str, expires: u64) {
    let json = serde_json::json!({ "token": token, "expires": expires });
    let _ = std::fs::write(pair_token_path(base), json.to_string());
}

fn load_pair_token(base: &std::path::Path) -> Option<(String, u64)> {
    let text = std::fs::read_to_string(pair_token_path(base)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some((
        v.get("token")?.as_str()?.to_string(),
        v.get("expires")?.as_u64()?,
    ))
}

fn boot_watch_path(base: &std::path::Path) -> PathBuf {
    base.join("boot_watch.json")
}

/// What the warden remembers about boots — see [`Warden::note_boot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BootWatch {
    /// The platform boot counter the last time the warden ran.
    pub last_boot_count: u64,
    /// How many boots it has missed since the counter was first seen.
    pub unexplained_boots: u32,
    /// When it last noticed it had missed one (unix secs).
    pub last_noticed_at: u64,
}

/// Where the last emitted STATUS `seq` lives: the app's own device-protected
/// files dir, beside the machine key — not a cache dir the platform may clear.
fn status_seq_path(base: &Path) -> PathBuf {
    base.join("status-seq")
}

/// The stored `seq`, or `None` when missing or unreadable (which
/// `StatusSeq::resume` answers from the wall clock).
fn load_status_seq(base: &Path) -> Option<u64> {
    std::fs::read_to_string(status_seq_path(base))
        .ok()
        .and_then(|s| charter_spine::status_emit::StatusSeq::parse_stored(&s))
}

/// Store `seq` atomically (temp → fsync → rename), so a torn write can never
/// leave a smaller number behind: the file holds the old value or the new.
fn store_status_seq(base: &Path, seq: u64) -> std::io::Result<()> {
    use std::io::Write as _;
    let path = status_seq_path(base);
    let tmp = base.join("status-seq.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(charter_spine::status_emit::StatusSeq::format_stored(seq).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)
}

/// Where the last complete inbox read's time lives, beside `status-seq` in
/// device-protected storage, so it reads before the first unlock.
fn poll_cursor_path(base: &Path) -> PathBuf {
    base.join("poll-cursor")
}

/// The stored last complete inbox read, or `None` when missing or
/// unreadable (the next poll then looks back the full clause window).
fn load_poll_cursor(base: &Path) -> Option<u64> {
    std::fs::read_to_string(poll_cursor_path(base))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Store the last complete inbox read atomically (temp, fsync, rename).
fn store_poll_cursor(base: &Path, at: u64) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = base.join("poll-cursor.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(at.to_string().as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, poll_cursor_path(base))
}

/// Wall-clock unix milliseconds (0 if the clock reads before the epoch).
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_boot_watch(base: &std::path::Path) -> Option<BootWatch> {
    let text = std::fs::read_to_string(boot_watch_path(base)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_boot_watch(base: &std::path::Path, w: &BootWatch) {
    if let Ok(json) = serde_json::to_string(w) {
        let _ = std::fs::write(boot_watch_path(base), json);
    }
}

/// The daily cap the enforcer actually applies, for the ward's lock copy
/// (G-8), decided in the same order as `quota_parts_signed_pooled`: a version
/// this build does not implement enforces ZERO, `revoked` lifts the cap, and
/// `paused` enforces ZERO — whatever caps the body names, so the raw
/// `dailyMinutes` ("up to 2h a day") would be a promise the device is not
/// keeping. Otherwise it is the signed daily figure. `None` = no daily cap.
fn effective_daily_cap_secs(b: &GrantBudget) -> Option<u64> {
    if !b.is_supported_version() {
        return Some(0);
    }
    if b.revoked == Some(true) {
        return None;
    }
    if b.paused == Some(true) {
        return Some(0);
    }
    b.daily_minutes.map(|m| u64::from(m) * 60)
}

/// Why an ask could not be submitted, as it crosses to Kotlin (G-7).
///
/// `code` is for the app to branch on; `message` is shown to the ward ONLY
/// for [`SubmitError::RATE_LIMITED`], whose wording the broker writes for
/// them. Every other code is a fault the ward cannot act on, and the app keeps
/// its own "try again" copy for those.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitError {
    pub code: &'static str,
    pub message: String,
}

impl SubmitError {
    /// Over the per-caller ask cap: outstanding asks or asks per hour.
    pub const RATE_LIMITED: &'static str = "rate-limited";
    /// No broker: unpaired, no relay pinned, or degraded (no machine key).
    pub const NOT_PAIRED: &'static str = "not-paired";
    /// The request itself is malformed (a bug on the calling side).
    pub const INVALID: &'static str = "invalid";
    /// Anything else the broker refused with (store or transport fault).
    pub const FAILED: &'static str = "failed";

    fn new(code: &'static str, message: impl Into<String>) -> Self {
        SubmitError {
            code,
            message: message.into(),
        }
    }

    fn from_broker(e: charter_spine::BrokerError) -> Self {
        use charter_spine::BrokerError;
        match e {
            // Verbatim: the broker words this for the ward.
            BrokerError::RateLimited(msg) => Self::new(Self::RATE_LIMITED, msg),
            BrokerError::NotPaired => Self::new(Self::NOT_PAIRED, "not paired"),
            BrokerError::Invalid(m) => Self::new(Self::INVALID, m),
            other => Self::new(Self::FAILED, other.to_string()),
        }
    }

    /// The `{"error":…,"code":…}` envelope Kotlin's `submitRequest` reads.
    pub fn to_json(&self) -> String {
        serde_json::json!({ "error": self.message, "code": self.code }).to_string()
    }
}

/// Whether a stored lifeline body can be used at all: this build's version
/// and valid by its own rules. Anything else is treated exactly as a body that
/// would not parse — no numbers (a garbage dial string is never rendered) and
/// the break-glass SAFETY NET (the escape hatch never depends on a clause we
/// cannot read). An unknown `v` is deliberately the malformed case, not a v1
/// one: serde drops fields it does not know, so a future `enabled: false`
/// renamed in v2 must not be half-read as something else (contract
/// §Versioning: an unknown version takes that kind's fail-safe).
fn lifeline_usable(p: &charter_proto::LifelineBody) -> bool {
    p.v == charter_proto::CLAUSE_VERSION && p.validate().is_ok()
}

/// Load (or, when absent, provision) the machine key under `base`.
///
/// Never an error (M6): a key that will not load leaves the warden degraded —
/// an unprovisioned signer (the zero pubkey, which cannot sign), no raw
/// secret, and the reason. `load_or_create_secret` already refuses to mint
/// over a key it merely failed to read, so a degraded start never orphans the
/// device's real identity; the next successful load picks it straight back up.
fn load_machine_key(
    base: &Path,
) -> (
    RealMachineSigner,
    Option<zeroize::Zeroizing<[u8; 32]>>,
    Option<String>,
) {
    match RealMachineSigner::load_or_create_secret(base.join("machine.key")) {
        Ok(sk) => (
            RealMachineSigner::from_secret(sk),
            Some(zeroize::Zeroizing::new(sk)),
            None,
        ),
        Err(e) => (
            // An all-zero scalar is not a valid key, so this is the
            // unprovisioned signer: its pubkey is zero and `sign` refuses.
            RealMachineSigner::from_secret([0u8; 32]),
            None,
            Some(format!("machine key unavailable: {e:?}")),
        ),
    }
}

fn load_battery(
    store: &RealPairingStore,
) -> Option<charter_transport::relay_config::BatterySettings> {
    store
        .load()
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str::<Pairing>(&json).ok())
        .and_then(|p| p.battery)
}

/// A pairing read from disk: `(guardian, subject, relays, paired_at)`.
type LoadedPairing = (Option<PubKey>, Option<PubKey>, Vec<String>, u64);

/// `Err` when the record exists but cannot be READ, or reads but does not
/// parse to a guardian (F2, N3) — the caller holds the device as paired then.
/// Only an ABSENT record is unpaired: a release removes the file, it never
/// leaves a body behind.
fn load_pairing(store: &RealPairingStore) -> Result<LoadedPairing, String> {
    let json = match store.load() {
        Ok(Some(j)) => j,
        Ok(None) => return Ok((None, None, Vec::new(), 0)),
        Err(e) => return Err(format!("pairing unreadable: {e:?}")),
    };
    // The full pinned `Pairing` (what `pair`/`set_pairing` write today).
    if let Ok(mut p) = serde_json::from_str::<Pairing>(&json) {
        if charter_transport::relay_config::migrate_legacy_relays(&mut p) {
            let recovered = serde_json::to_string_pretty(&p).map_err(|e| e.to_string())?;
            if let Err(e) = store.save(&recovered) {
                eprintln!("charter: could not persist relay recovery: {e:?}");
            }
        }
        return Ok((
            Some(p.guardian_pubkey),
            Some(p.subject_pubkey),
            p.relays,
            p.paired_at,
        ));
    }
    // Legacy `{guardian, subject}` shape from the pre-relay onboarding builds:
    // still paired for enforcement, no relays until re-paired. No paired_at
    // on this shape (0 = "unknown/always stale-checkable" — see try_apply_releases).
    let v: serde_json::Value = match serde_json::from_str(&json) {
        Ok(v) => v,
        Err(_) => return Err("pairing unreadable: record does not parse".into()),
    };
    let g = v
        .get("guardian")
        .and_then(|x| x.as_str())
        .and_then(|s| PubKey::from_hex(s).ok());
    let s = v
        .get("subject")
        .and_then(|x| x.as_str())
        .and_then(|s| PubKey::from_hex(s).ok());
    if g.is_none() {
        return Err("pairing unreadable: record names no guardian".into());
    }
    Ok((g, s, Vec::new(), 0))
}

/// The process-global warden.
pub static WARDEN: Mutex<Option<Warden>> = Mutex::new(None);

/// A validated ask, ready to send without the warden lock.
pub struct PreparedSubmit {
    broker: std::sync::Arc<AndroidBroker>,
    rt: std::sync::Arc<tokio::runtime::Runtime>,
    op: charter_proto::OpType,
    params: serde_json::Value,
}

impl PreparedSubmit {
    /// Publish it: network I/O, up to a relay's connect and reply timeouts.
    pub fn send(self) -> Result<String, SubmitError> {
        self.rt
            .block_on(self.broker.submit(self.op, self.params, None))
            .map(|id| id.to_hex())
            .map_err(SubmitError::from_broker)
    }
}

/// Send an ask with the warden lock held only to validate it, never across
/// the publish: a relay that accepts the connection and then says nothing
/// would otherwise stall every enforcement tick and the emergency unlock
/// behind it, as [`poll_once_locked`] already avoids for the poll.
pub fn submit_request_locked(
    lock: &Mutex<Option<Warden>>,
    op: &str,
    params_json: &str,
) -> Result<String, SubmitError> {
    let prepared = {
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(w) => w.prepare_submit(op, params_json)?,
            None => return Err(SubmitError::new(SubmitError::NOT_PAIRED, "not initialized")),
        }
    };
    prepared.send()
}

/// One full slow-tick poll against `lock`, holding it only around state
/// transitions — both network phases (clause poll, STATUS publish) run with
/// the lock RELEASED, so the 2s enforcement tick is never stalled by a slow
/// relay (hardening #14). A poisoned lock recovers (same policy as lib.rs).
pub fn poll_once_locked(lock: &Mutex<Option<Warden>>, now: u64) -> dto::PollResult {
    fn guard(lock: &Mutex<Option<Warden>>) -> std::sync::MutexGuard<'_, Option<Warden>> {
        lock.lock().unwrap_or_else(|p| p.into_inner())
    }
    let mut out = dto::PollResult {
        polled: false,
        clauses_seen: 0,
        clauses_accepted: 0,
        status_emitted: false,
        publish_failures: 0,
        released: false,
        reason: String::new(),
    };

    // Phase 1 (locked): snapshot the relay + broker handles + cursor.
    let (relay, since, broker, rt) = {
        match guard(lock).as_mut() {
            None => {
                out.reason = "warden not initialized".into();
                return out;
            }
            Some(w) => {
                // Degraded (M6): each slow round tries the key again first,
                // and an unreadable pairing (F2) with it.
                w.retry_machine_key();
                w.retry_pairing();
                match w.poll_prepare(now) {
                    Ok(x) => x,
                    Err(reason) => {
                        out.reason = reason;
                        return out;
                    }
                }
            }
        }
    };
    out.polled = true;

    // Phase 2 (unlocked): network. First retry anything parked in the offline
    // spool (§2.2 — REQUESTs queued while offline, stale-but-unsent STATUS).
    let (spool_sent, _spool_left) = relay.drain_outbox(now);
    if spool_sent > 0 {
        out.reason = format!("spool: {spool_sent} retried");
    }

    // ONE read of the inbox this round, resuming whatever a relay left
    // unread last time. A guardian RELEASE wins over anything else in it — if
    // the parent unpaired the device, we must stop enforcing, not process one
    // more clause. Verify + apply (locked); on release, return immediately.
    // Any SCREEN_LOCK_RESET in it is handled next.
    let inbox = relay.poll_inbox(since, now);
    if let Ok(read) = &inbox {
        if !read.releases.is_empty() {
            if let Some(w) = guard(lock).as_mut() {
                let (applied, detail) = w.try_apply_releases(&read.releases, now);
                if applied {
                    out.released = true;
                    out.reason = format!("released by guardian | {detail}");
                    return out;
                }
                out.reason = detail;
            }
        }
        if !read.screen_lock_resets.is_empty() {
            if let Some(w) = guard(lock).as_mut() {
                let detail = w.absorb_screen_lock_resets(&read.screen_lock_resets, now);
                if !detail.is_empty() {
                    out.reason = if out.reason.is_empty() {
                        detail
                    } else {
                        format!("{} | {detail}", out.reason)
                    };
                }
            }
        }
    }
    let (inbox_complete, inbox_flooded) = inbox
        .as_ref()
        .map(|r| (r.complete, r.flooded_seconds))
        .unwrap_or((false, 0));

    // With a broker, ONE authoritative round pulls grants + clauses + curator
    // lists, verifies, stores, and enacts (the spine path — same as
    // charterd). Without one (legacy/test), the inbox read's clauses.
    // The broker path does the pulling, verifying and storing itself, so there
    // is nothing left for `poll_absorb` to absorb — but its counts are the ONLY
    // honest answer to "did anything arrive?". Reporting the empty vec's zeros
    // instead made the diagnostic read "nothing has ever been delivered" on a
    // device that was applying clauses perfectly well (Blue Tablet, 2026-07-29).
    let mut broker_counts = charter_spine::broker::PollCounts::default();
    let received = if let Some(b) = &broker {
        broker_counts = rt.block_on(b.poll_once());
        Vec::new()
    } else {
        match inbox {
            Ok(r) => r.clauses,
            Err(e) => {
                // Offline is routine on a phone: keep enforcing from the
                // cached clauses; report and retry next slow tick.
                if let Some(w) = guard(lock).as_mut() {
                    w.note_relay_health(true);
                }
                out.reason = e;
                return out;
            }
        }
    };
    // Bring-up diagnostic: nothing unwrapped — distinguish "nothing arrives"
    // from "wraps arrive but fail to unwrap" (key/jitter mismatch).
    if broker.is_none() && received.is_empty() {
        if let Ok(raw) = relay.probe_raw_wraps(since) {
            out.reason = format!("0 clauses unwrapped of {raw} raw wraps");
        }
    }

    // Phase 3 (locked): authenticate + store (legacy path); mirror the ward's
    // clauses for the broker's EOD cap; decide whether STATUS is due.
    let status_due = {
        match guard(lock).as_mut() {
            None => {
                out.reason = "warden shut down mid-poll".into();
                return out;
            }
            Some(w) => {
                // Before the STATUS below is built, so it carries this round.
                // The legacy path leaves the counts at default (reached).
                w.note_relay_health(broker_counts.relays_unreachable);
                let (seen, accepted, due) = w.poll_absorb(received, now);
                // After this round's clauses are filed, so a window is
                // passed only once what it brought is in.
                w.note_inbox_read(now, inbox_complete);
                w.note_poll_window(
                    !inbox_complete || broker_counts.window_incomplete,
                    inbox_flooded.saturating_add(broker_counts.flooded_seconds),
                );
                // Exactly one of these is ever non-zero: the broker path leaves
                // `received` empty, the legacy path leaves the broker counts at
                // default. Summing keeps both honest without a second branch.
                out.clauses_seen = seen + broker_counts.clauses_seen;
                out.clauses_accepted = accepted + broker_counts.clauses_accepted;
                if broker.is_some() {
                    w.mirror_ward_clauses();
                }
                // Level-triggered: a freshly absorbed (or long-stored) update
                // clause parks its install directive within this same poll.
                w.check_self_update(now);
                due
            }
        }
    };

    // Phase 3b: flush any spooled break-glass audits — the ward's emergency
    // unlock happened immediately; this is the LOUD half catching up
    // (offline it waited here, durably). Each audit's wrap is built ONCE
    // (locked: the spool is read-modify-written beside `break_glass`, and the
    // build is local crypto), journaled, and only then offered to the link
    // outbox; the relays (unlocked) get that identical wrap every round until
    // one takes it. Rebuilding per round made a new event — and a new
    // "override" alert on the guardian's phone over the local link — every
    // ~15 s. A wrap that has waited over a day is rebuilt once a day, so no
    // copy falls outside the guardian's two-day freshness window.
    {
        let wraps = guard(lock)
            .as_ref()
            .map(|w| {
                w.break_glass.wraps_to_publish(
                    now,
                    w.guardian_hex().as_deref(),
                    |tags| relay.build_audit_wrap(tags.to_vec(), now),
                    |wrap| relay.offer_audit_local(wrap),
                )
            })
            .unwrap_or_default();
        let mut sent = Vec::new();
        for wrap in wraps {
            let id = wrap.id;
            if relay.publish_wrap(wrap).is_err() {
                break;
            }
            sent.push(id);
        }
        if !sent.is_empty() {
            if let Some(w) = guard(lock).as_ref() {
                w.break_glass.mark_sent(&sent);
            }
        }
    }

    // Phase 4 (unlocked): publish the STATUS heartbeat.
    if let Some(status) = status_due {
        match serde_json::to_string(&status) {
            Ok(json) => match relay.emit_status(&json, now) {
                Ok(accepted) if accepted > 0 => {
                    out.status_emitted = true;
                    // Phase 5 (locked): record it for the throttle.
                    if let Some(w) = guard(lock).as_mut() {
                        w.mark_status_emitted(status);
                    }
                }
                Ok(_) => {
                    out.publish_failures += 1;
                    if let Some(w) = guard(lock).as_mut() {
                        w.note_status_undelivered(&status);
                    }
                }
                Err(e) => {
                    out.publish_failures += 1;
                    if let Some(w) = guard(lock).as_mut() {
                        w.note_status_undelivered(&status);
                    }
                    out.reason = if out.reason.is_empty() {
                        e
                    } else {
                        format!("{}; {e}", out.reason)
                    };
                }
            },
            Err(_) => out.publish_failures += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use charter_verify::test_support::{ClauseBuilder, TestGuardian};
    use serde_json::json;

    // Mon 2026-06-29, Europe/London. Inside a 16:00-20:00 window vs after it.
    const IN_WINDOW: i64 = 1_782_752_400; // 18:00 BST
    const AFTER_WINDOW: i64 = 1_782_766_800; // 22:00 BST

    /// The pinned test guardian's raw secret (SeedSigner::from_seed sets the
    /// low byte) — needed to author NIP-59 seals guardian-side in tests.
    fn guardian_sk() -> [u8; 32] {
        let mut s = [0u8; 32];
        s[31] = 0x11;
        s
    }

    fn temp_base(label: &str) -> PathBuf {
        // Unique per test so parallel tests don't share file-backed stores.
        let mut p = std::env::temp_dir();
        p.push(format!("charter-jni-test-{}-{}", std::process::id(), label));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn after_school_schedule(issued_at: u64) -> serde_json::Value {
        json!({
            "v": 1,
            "tz": "Europe/London",
            "weekly": { "mon": [{ "start": "16:00", "end": "20:00" }] },
            "issuedAt": issued_at
        })
    }

    fn locked(decisions: &[dto::ChildDecision]) -> bool {
        decisions.first().map(|d| d.locked).unwrap_or(false)
    }

    fn configured(decisions: &[dto::ChildDecision]) -> bool {
        decisions.first().map(|d| d.configured).unwrap_or(false)
    }

    /// Putting an ALREADY-RULED device to sleep. The fresh-warden case below
    /// passes happily while this one is what a guardian actually does: the
    /// tablet has a schedule, they turn on "Off unless I open it", and the
    /// dormant clause must REPLACE the standing week rather than lose to it.
    ///
    /// Written after the Blue Tablet sat on "Outside allowed hours — back in
    /// 4h 12m" while a signed dormant clause was published and acknowledged
    /// (2026-07-29 — which turned out to be poll latency, not a defect, but
    /// the replacement path had no test either way).
    #[test]
    fn a_dormant_clause_replaces_a_standing_schedule() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x52);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let subj = ward.pubkey().to_hex();

        // 1) The guardian first gives it an after-school window.
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        assert!(res.accepted, "schedule rejected: {}", res.reason);
        let d = w.tick(Some(&subj), true, AFTER_WINDOW, None);
        assert!(locked(&d), "locked outside the window");
        assert!(
            w.lock_info(AFTER_WINDOW).come_back.contains("come back"),
            "a windowed schedule names an hour to return"
        );

        // 2) Then puts the device to sleep.
        let dormant = json!({
            "v": 1, "tz": "Europe/London", "weekly": {}, "paused": true, "issuedAt": 2
        });
        let ev = ClauseBuilder::schedule(2)
            .subject(ward.pubkey())
            .body(dormant)
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), AFTER_WINDOW as u64);
        assert!(res.accepted, "dormant clause rejected: {}", res.reason);

        let d = w.tick(Some(&subj), true, AFTER_WINDOW + 1, None);
        assert!(locked(&d), "still locked");
        let info = w.lock_info(AFTER_WINDOW + 1);
        assert_eq!(
            info.title, "This device is off",
            "the dormant clause must supersede the standing week"
        );
        assert!(
            !info.come_back.contains("come back"),
            "a dormant device has no hour to name, got {:?}",
            info.come_back
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A device that is off until a guardian opens it (spec 2026-07-28): the
    /// spare family tablet. Two things must hold together, and the second is
    /// the one a refactor breaks silently.
    ///
    /// 1. It must not tell the child to wait for a window. There isn't one.
    /// 2. It must STILL lock with reason "schedule", so a gift routes to the
    ///    schedule pool. Give it a fourth reason and the grant goes to the
    ///    budget pool, which cannot open a schedule lock — the guardian taps
    ///    "Give time", is told it was sent, and the tablet stays shut.
    #[test]
    fn a_dormant_device_says_so_and_a_gift_still_opens_it() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x51);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // What MyCharter writes for "Off unless I open it": an empty week,
        // encoded explicitly as wire-paused so the device cannot read it as
        // "no schedule, always allowed".
        let dormant =
            json!({"v": 1, "tz": "Europe/London", "weekly": {}, "paused": true, "issuedAt": 1});
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(dormant)
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        assert!(res.accepted, "dormant clause rejected: {}", res.reason);

        let subj = ward.pubkey().to_hex();
        let d = w.tick(Some(&subj), true, IN_WINDOW, None);
        assert!(locked(&d), "a dormant device is locked even mid-afternoon");
        assert_eq!(
            d[0].reason, "schedule",
            "the routing reason must not change"
        );

        // (1) The copy is honest.
        let info = w.lock_info(IN_WINDOW);
        assert_eq!(info.title, "This device is off");
        assert!(
            !info.title.contains("Outside allowed hours"),
            "there are no allowed hours to be outside of"
        );
        assert!(
            !info.come_back.contains("come back"),
            "no hour can be named, so none may be promised: {:?}",
            info.come_back
        );

        // (2) The guardian opens it for ten minutes, and it actually opens.
        let expires = IN_WINDOW as u64 + 6 * 3600;
        let gift = ClauseBuilder::gift(IN_WINDOW as u64 - 20, "open-it", 10, expires)
            .subject(ward.pubkey())
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&gift).unwrap(), IN_WINDOW as u64);
        assert!(res.accepted, "gift rejected: {}", res.reason);

        let d = w.tick(Some(&subj), true, IN_WINDOW + 1, None);
        assert!(!locked(&d), "a gift must open a dormant device");
        let left = w.time_left(IN_WINDOW + 2).schedule_secs;
        assert!(
            left > 0 && left <= 10 * 60,
            "the ten minutes must land on the SCHEDULE pool, got {left}s"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn schedule_locks_outside_the_window_and_unlocks_inside() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // Guardian signs an after-school schedule targeting the ward.
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&guardian);
        let ev_json = serde_json::to_string(&ev).unwrap();
        let res = w.ingest_clause(&ev_json, IN_WINDOW as u64);
        assert!(res.accepted, "clause rejected: {}", res.reason);

        // Inside the window → not locked.
        let subj = ward.pubkey().to_hex();
        let d = w.tick(Some(&subj), true, IN_WINDOW, None);
        assert!(!locked(&d), "should be unlocked inside the window");

        // Inside the window a charter exists → configured=true (so the Kotlin
        // side keeps the install-lockdown up even while unlocked — the fix for
        // the review's critical fail-open).
        assert!(
            configured(&d),
            "a charted ward must report configured even when unlocked"
        );

        // After the window → locked (Kotlin drives the lock level-triggered).
        let d = w.tick(Some(&subj), true, AFTER_WINDOW, None);
        assert!(locked(&d), "should be locked after the window");
        assert!(configured(&d), "still configured when locked");
        assert_eq!(d[0].reason, "schedule");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A paired ward with NO time rules yet is still stoppable — the contract's
    /// "an unbounded charter (no clauses at all) is capped too". The tick used
    /// to go inert before consulting the stand-down, while STATUS reported
    /// "standdown": the guardian's app claiming a lock the phone never
    /// enforced.
    #[test]
    fn a_stand_down_stops_a_ward_with_no_rules() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let now = IN_WINDOW as u64;
        let ev = ClauseBuilder::stand_down(now, "sd-norules", now + 4 * 3600)
            .subject(ward.pubkey())
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), now);
        assert!(res.accepted, "clause rejected: {}", res.reason);

        let subj = ward.pubkey().to_hex();
        // First sight: she is owed her minute, not the lock.
        let d = w.tick(Some(&subj), true, IN_WINDOW, None);
        assert!(!locked(&d), "the grace comes before the lock");
        assert!(
            configured(&d),
            "a standing stand-down must reach Kotlin as enforceable"
        );
        // Past the minute: the lock lands, named for the person who called it.
        let d = w.tick(Some(&subj), true, IN_WINDOW + 61, None);
        assert!(locked(&d), "a ward with no rules must still be stoppable");
        assert_eq!(d[0].reason, "standdown");
        assert!(configured(&d));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The shade must name the person. A stood-down ward once saw a locked
    /// screen headlined "Unlocked": lock_info had no "standdown" arm, and the
    /// shared child-facing copy in `enforcer_runtime::lock_message` was being
    /// re-derived platform-side, against its own doc.
    #[test]
    fn the_stand_down_shade_names_the_person() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let now = IN_WINDOW as u64;
        // An ordinary charted ward: a generous budget, nowhere near spent.
        let budget = ClauseBuilder::budget(now)
            .subject(ward.pubkey())
            .build(&guardian);
        w.ingest_clause(&serde_json::to_string(&budget).unwrap(), now);
        let sd = ClauseBuilder::stand_down(now, "sd-shade", now + 4 * 3600)
            .subject(ward.pubkey())
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&sd).unwrap(), now);
        assert!(res.accepted, "clause rejected: {}", res.reason);

        let subj = ward.pubkey().to_hex();
        w.tick(Some(&subj), true, IN_WINDOW, None);
        let d = w.tick(Some(&subj), true, IN_WINDOW + 61, None);
        assert!(locked(&d), "the stand-down lock must land");
        assert_eq!(d[0].reason, "standdown");

        let info = w.lock_info(IN_WINDOW + 61);
        assert!(info.locked);
        assert_eq!(
            info.title, "That's it for today",
            "the shade must render the shared stand-down copy, not fall through"
        );
        assert!(
            info.come_back.contains("guardian"),
            "the way back is a person: {}",
            info.come_back
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A gift needs no ask: a guardian-signed `gift` clause unlocks a ward the
    /// schedule has shut out, applies EXACTLY once however many ticks read it,
    /// and a second gift genuinely adds again.
    #[test]
    fn a_gift_adds_time_without_any_request() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&guardian);
        w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        let subj = ward.pubkey().to_hex();

        // Shut out by the schedule, with no ask outstanding — the case that had
        // no answer before: a guardian could only rewrite the schedule.
        let d = w.tick(Some(&subj), true, AFTER_WINDOW, None);
        assert!(locked(&d), "locked after the window");

        // The guardian gives 30 minutes, unprompted.
        let expires = AFTER_WINDOW as u64 + 6 * 3600;
        let gift = ClauseBuilder::gift(AFTER_WINDOW as u64 - 20, "gift-1", 30, expires)
            .subject(ward.pubkey())
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&gift).unwrap(), AFTER_WINDOW as u64);
        assert!(res.accepted, "gift clause rejected: {}", res.reason);

        let d = w.tick(Some(&subj), true, AFTER_WINDOW + 1, None);
        assert!(!locked(&d), "a gift must open a schedule-locked ward");

        // The clause is re-read every tick; the ledger's id keeps it to 30.
        let left_after_first = w.time_left(AFTER_WINDOW + 2).schedule_secs;
        for i in 2..8 {
            w.tick(Some(&subj), true, AFTER_WINDOW + i, None);
        }
        let left_later = w.time_left(AFTER_WINDOW + 8).schedule_secs;
        assert!(
            left_later <= left_after_first,
            "a re-read gift must never top itself back up ({left_after_first} → {left_later})",
        );
        assert!(
            left_later > 0 && left_later <= 30 * 60,
            "one gift is 30 minutes, not more: {left_later}s",
        );

        // A SECOND gift is a new id, so it genuinely adds again.
        let gift2 = ClauseBuilder::gift(AFTER_WINDOW as u64 - 10, "gift-2", 15, expires)
            .subject(ward.pubkey())
            .build(&guardian);
        let res = w.ingest_clause(
            &serde_json::to_string(&gift2).unwrap(),
            AFTER_WINDOW as u64 + 9,
        );
        assert!(res.accepted, "second gift rejected: {}", res.reason);
        w.tick(Some(&subj), true, AFTER_WINDOW + 10, None);
        let after_second = w.time_left(AFTER_WINDOW + 10).schedule_secs;
        assert!(
            after_second > left_later,
            "a second gift must add ({left_later} → {after_second})",
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Gifts go by id on this warden's own path: an older gift that arrives
    /// after a newer one still lands, both are retired once the ledger is
    /// saved, neither lands again when the ledger's day rolls, a replay is
    /// refused, and a release and re-pair do not bring them back.
    #[test]
    fn gifts_land_by_id_are_retired_once_saved_and_never_land_twice() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&guardian);
        w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        let subj = ward.pubkey().to_hex();
        assert!(locked(&w.tick(Some(&subj), true, AFTER_WINDOW, None)));

        // 02:00 the next morning, inside the two-day retention.
        let expires = AFTER_WINDOW as u64 + 4 * 3600;
        let older = ClauseBuilder::gift(AFTER_WINDOW as u64 - 100, "older", 30, expires)
            .subject(ward.pubkey())
            .build(&guardian);
        let newer = ClauseBuilder::gift(AFTER_WINDOW as u64 - 50, "newer", 15, expires)
            .subject(ward.pubkey())
            .build(&guardian);
        let older = serde_json::to_string(&older).unwrap();
        let newer = serde_json::to_string(&newer).unwrap();
        let at = AFTER_WINDOW as u64;
        assert!(w.ingest_clause(&newer, at).accepted);
        let res = w.ingest_clause(&older, at);
        assert!(
            res.accepted,
            "the older gift is not shut out: {}",
            res.reason
        );

        let d = w.tick(Some(&subj), true, AFTER_WINDOW + 1, None);
        assert!(
            d[0].effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { minutes: 45 })),
            "both gifts land: {:?}",
            d[0].effects
        );
        assert!(w.gifts_now(at + 2).is_empty(), "retired once saved");

        // 00:30: the ledger has rolled to a new day, the gifts still live.
        let d = w.tick(Some(&subj), true, AFTER_WINDOW + 9_000, None);
        assert!(
            !d[0]
                .effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { .. })),
            "a retired gift never lands twice: {:?}",
            d[0].effects
        );
        assert!(
            !w.ingest_clause(&older, at + 9_000).accepted,
            "replay refused"
        );

        // A release and re-pair keep the retired ids.
        w.apply_release(at + 9_000);
        w.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        assert!(!w.ingest_clause(&older, at + 9_001).accepted);
        assert!(w.gifts_now(at + 9_001).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// This warden's own clause path refuses a clause issued more than the
    /// grace before its pairing, as the broker does, and counts it for STATUS.
    #[test]
    fn the_own_clause_path_refuses_a_clause_from_before_the_pairing() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let paired = IN_WINDOW as u64;
        w.pair(&uri, paired).unwrap();
        let stale = paired - charter_verify::CLAUSE_PAIRING_GRACE_SECS - 10;
        let ev = ClauseBuilder::budget(stale).build(&guardian);
        let json = serde_json::to_string(&ev).unwrap();
        let res = w.ingest_clause(&json, paired + 10);
        assert!(
            !res.accepted,
            "an earlier pairing's clause configures nothing"
        );
        assert!(!w.ingest_clause(&json, paired + 20).accepted);
        assert_eq!(w.floor_refused.len(), 1, "counted once per clause");
        let status = w.build_status(paired + 20).expect("status");
        assert_eq!(status.pairing_floor_refusals, Some(1), "STATUS says so");
        let fresh = ClauseBuilder::budget(paired - 3600).build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&fresh).unwrap(), paired + 30);
        assert!(res.accepted, "within the grace: {}", res.reason);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An expired gift is dead: the phone that spent the evening offline must
    /// not wake up tomorrow and apply yesterday's half hour.
    #[test]
    fn an_expired_gift_gives_nothing() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&guardian);
        w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        let subj = ward.pubkey().to_hex();

        // Expires BEFORE the tick that would apply it.
        let gift = ClauseBuilder::gift(2, "stale", 30, AFTER_WINDOW as u64)
            .subject(ward.pubkey())
            .build(&guardian);
        w.ingest_clause(&serde_json::to_string(&gift).unwrap(), IN_WINDOW as u64);

        let d = w.tick(Some(&subj), true, AFTER_WINDOW + 60, None);
        assert!(locked(&d), "an expired gift must not unlock anything");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The standing per-app (D3) clause: a guardian-signed apps clause is stored
    /// and surfaced via `app_policy()`; a later paused one lifts it (fail-closed).
    #[test]
    fn apps_clause_drives_the_per_app_policy() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No apps clause yet → no per-app policy.
        assert!(
            w.app_policy(100).unwrap().is_empty(),
            "no policy before any apps clause"
        );

        // Guardian blocks a package for the ward.
        let ev = ClauseBuilder::apps(1)
            .subject(ward.pubkey())
            .body(json!({"v":1,"posture":"blocklist","blocked":["app.example.block"],"issuedAt":1}))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(res.accepted, "apps clause rejected: {}", res.reason);

        let policy = w.app_policy(100).unwrap();
        assert!(policy.contains("blocklist"), "policy: {policy}");
        assert!(policy.contains("app.example.block"), "policy: {policy}");

        // A later PAUSED clause (higher issuedAt) lifts it — fail-closed to empty.
        let ev2 = ClauseBuilder::apps(2)
            .subject(ward.pubkey())
            .body(json!({"v":1,"posture":"blocklist","blocked":["app.example.block"],"paused":true,"issuedAt":2}))
            .build(&guardian);
        let res2 = w.ingest_clause(&serde_json::to_string(&ev2).unwrap(), 200);
        assert!(res2.accepted, "paused clause rejected: {}", res2.reason);
        assert!(
            w.app_policy(200).unwrap().is_empty(),
            "paused apps clause suspends nothing"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `hidden` ("remove from device") outlives `paused`: a paused clause that
    /// names hidden apps still reaches Kotlin, with the blocking lists emptied
    /// so nothing is suspended while the tidy stands (2026-08-27).
    #[test]
    fn paused_apps_clause_still_carries_hidden_with_lists_emptied() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder::apps(1)
            .subject(ward.pubkey())
            .body(json!({
                "v":1,"posture":"blocklist","blocked":["app.example.block"],
                "askFirst":["app.example.block"],
                "holds":[{"pkg":"app.example.block","state":"allowed","untilUnix":500}],
                "hidden":["com.samsung.android.bixby.agent"],
                "paused":true,"issuedAt":1
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(res.accepted, "clause rejected: {}", res.reason);

        let policy: serde_json::Value = serde_json::from_str(&w.app_policy(100).unwrap())
            .expect("paused-with-hidden is surfaced");
        assert_eq!(policy["hidden"], json!(["com.samsung.android.bixby.agent"]));
        assert_eq!(policy["paused"], json!(true));
        // Nothing to suspend: the lists are emptied, not merely flagged.
        assert!(policy
            .get("blocked")
            .is_none_or(|b| b.as_array().unwrap().is_empty()));
        assert!(policy
            .get("allowed")
            .is_none_or(|a| a.as_array().unwrap().is_empty()));
        assert!(policy.get("holds").is_none(), "holds dissolved: {policy}");
        assert!(
            policy.get("askFirst").is_none(),
            "askFirst dropped: {policy}"
        );

        // A live one keeps the whole policy AND the hidden list.
        let ev2 = ClauseBuilder::apps(2)
            .subject(ward.pubkey())
            .body(
                json!({"v":1,"posture":"blocklist","blocked":["app.example.block"],
                "hidden":["com.samsung.android.bixby.agent"],"issuedAt":2}),
            )
            .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ev2).unwrap(), 200)
                .accepted
        );
        let live = w.app_policy(200).unwrap();
        assert!(
            live.contains("app.example.block") && live.contains("bixby"),
            "live: {live}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A time-boxed HOLD inside the apps clause: the guardian lets one blocked
    /// app through for an hour, and the phone puts it back on its own. This is
    /// the case that made the feature exist — a standing toggle flipped "just
    /// for now" is a rule change nobody remembers to undo.
    #[test]
    fn an_app_hold_opens_one_app_and_closes_it_again() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // Vanadium STAYS on the blocklist; it is merely held open until t+3600.
        let issued: i64 = 1000;
        let ev = ClauseBuilder::apps(1)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1,
                "posture": "blocklist",
                "blocked": ["org.chromium.vanadium", "app.example.other"],
                "holds": [{
                    "pkg": "org.chromium.vanadium",
                    "state": "allowed",
                    "untilUnix": issued + 3600,
                }],
                "issuedAt": issued,
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), issued as u64);
        assert!(
            res.accepted,
            "apps clause with a hold rejected: {}",
            res.reason
        );

        // During the hold: Vanadium is not in the enforced set, the other app is.
        let during = w.app_policy(issued + 60).unwrap();
        assert!(
            !during.contains("org.chromium.vanadium"),
            "held app still enforced as blocked: {during}"
        );
        assert!(during.contains("app.example.other"), "policy: {during}");
        assert!(
            !during.contains("holds"),
            "the enforced policy must be lists, not holds: {during}"
        );

        // …and the ward can be told about it.
        let holds = w.app_holds(issued + 60);
        assert!(holds.contains("org.chromium.vanadium"), "holds: {holds}");
        assert!(holds.contains("allowed"), "holds: {holds}");

        // AT the instant it ends — no new clause, no guardian action.
        let after = w.app_policy(issued + 3600).unwrap();
        assert!(
            after.contains("org.chromium.vanadium"),
            "hold did not end on its own: {after}"
        );
        assert!(
            w.app_holds(issued + 3600).is_empty(),
            "a dead hold must not be announced"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// F1: under an ALLOWLIST posture, `blocked` is never populated by the
    /// clause itself (it is DERIVED — everything not in `allowed`), so the
    /// "Ask to open" list has to gate on `allowed` directly. Before this fix
    /// `ask_first_now` always checked `effective.blocked`, which is
    /// permanently empty under allowlist, so an allowlist family's on-request
    /// app never rendered an ask row at all — the affordance was dead.
    #[test]
    fn allowlist_ask_first_pkg_not_in_allowed_is_offered() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x46);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        w.set_installed_apps(
            &json!([{"pkg": "com.mojang.minecraftpe", "label": "Minecraft"}]).to_string(),
        );

        let ev = ClauseBuilder::apps(1)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1,
                "posture": "allowlist",
                "allowed": ["org.mozilla.fenix"],
                "askFirst": ["com.mojang.minecraftpe"],
                "issuedAt": 1,
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(
            res.accepted,
            "allowlist apps clause rejected: {}",
            res.reason
        );

        let payload: serde_json::Value = serde_json::from_str(&w.bucket_views_json(100)).unwrap();
        let ask_first = payload["askFirst"].as_array().expect("askFirst array");
        assert_eq!(ask_first.len(), 1, "payload: {payload}");
        assert_eq!(ask_first[0]["pkg"], "com.mojang.minecraftpe");
        assert_eq!(ask_first[0]["label"], "Minecraft");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// If an askFirst pkg is (incorrectly, upstream) ALSO in `allowed`, it is
    /// already running unconditionally — there is nothing to ask for, so it
    /// must not be offered (the mirror of the blocklist invariant).
    #[test]
    fn allowlist_ask_first_pkg_already_in_allowed_is_not_offered() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x47);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder::apps(1)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1,
                "posture": "allowlist",
                "allowed": ["com.mojang.minecraftpe"],
                "askFirst": ["com.mojang.minecraftpe"],
                "issuedAt": 1,
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(
            res.accepted,
            "allowlist apps clause rejected: {}",
            res.reason
        );

        let payload: serde_json::Value = serde_json::from_str(&w.bucket_views_json(100)).unwrap();
        let ask_first = payload["askFirst"].as_array().expect("askFirst array");
        assert!(ask_first.is_empty(), "payload: {payload}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The tethering clause (store_key 7): default-blocked before any clause;
    /// a guardian grant opens raw/filtered for a window that ends AT `until`;
    /// a superseding clause replaces the posture; `allow:none` revokes. Every
    /// failure direction lands on Blocked (fail-safe).
    #[test]
    fn update_clause_queues_url_install_when_behind() {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        let body = json!({
            "v": 1,
            "packageName": "org.forgesworn.charter",
            "versionCode": 21,
            "versionName": "0.21.0",
            "url": "https://charter.mysignet.app/charter-latest.apk",
            "apkSha256": sha_a,
            "signerCertSha256": sha_b,
        });

        // Behind (build 20 < clause 21): exactly one url directive, once.
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x46);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::Update,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(body.clone())
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000);
        assert!(res.accepted, "update clause rejected: {}", res.reason);

        w.check_self_update(1_000);
        let q = w.drain_installs(1_000);
        assert_eq!(q.len(), 1, "one directive queued");
        let p = &q[0];
        assert_eq!(p.req_id, sha_a, "keyed by the archive digest");
        assert_eq!(p.package_name, "org.forgesworn.charter");
        assert_eq!(p.version_code, Some(21));
        assert_eq!(p.source, "url");
        assert_eq!(
            p.url.as_deref(),
            Some("https://charter.mysignet.app/charter-latest.apk")
        );
        assert_eq!(p.apk_sha256.as_deref(), Some(sha_a.as_str()));
        assert_eq!(p.signer_cert_sha256, sha_b);

        // Idempotent: a second check never duplicates (req_id-keyed queue).
        w.check_self_update(1_001);
        assert_eq!(w.drain_installs(1_001).len(), 1, "still exactly one");
        let _ = std::fs::remove_dir_all(&base);

        // At the version (build 21 == clause 21): nothing queued.
        let base2 = temp_base(concat!(module_path!(), line!()));
        let mut w2 = Warden::init(base2.to_str().unwrap(), "enforce", 21).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let ev2 = ClauseBuilder {
            kind: charter_proto::ClauseKind::Update,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(body)
        .build(&guardian);
        assert!(
            w2.ingest_clause(&serde_json::to_string(&ev2).unwrap(), 1_000)
                .accepted
        );
        w2.check_self_update(1_000);
        assert!(
            w2.drain_installs(1_000).is_empty(),
            "at-or-past the version queues nothing"
        );
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// A url update the platform refuses for good is kept, reported and backed
    /// off, not parked afresh and downloaded again every round; a new url for
    /// the same archive tries again, a newer archive supersedes it, and a
    /// release clears the queue.
    #[test]
    fn a_terminal_self_update_is_kept_reported_and_backed_off() {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        let sha_c = "c".repeat(64);
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x46);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let issue = |w: &mut Warden, issued_at: u64, url: &str, sha: &str| {
            let ev = ClauseBuilder {
                kind: charter_proto::ClauseKind::Update,
                issued_at,
                body: json!({}),
                created_at: issued_at,
                subject: None,
            }
            .subject(ward.pubkey())
            .body(json!({
                "v": 1, "packageName": "org.forgesworn.charter", "versionCode": 21,
                "versionName": "0.21.0", "url": url, "apkSha256": sha,
                "signerCertSha256": sha_b,
            }))
            .build(&guardian);
            assert!(
                w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000)
                    .accepted
            );
        };
        issue(&mut w, 1, "https://example.org/a.apk", &sha_a);
        w.check_self_update(1_000);
        assert_eq!(w.drain_installs(1_000).len(), 1);
        // Counted as it started, before any result.
        assert_eq!(w.installs.get(&sha_a).unwrap().attempts, 1);
        w.install_result(&sha_a, "terminal", "the app isn't compatible");

        // The next round neither re-parks nor re-downloads it.
        w.check_self_update(1_001);
        assert!(w.drain_installs(1_001).is_empty(), "backed off");
        let health: serde_json::Value = serde_json::from_str(&w.install_health(1_001)).unwrap();
        assert_eq!(health["terminal"], json!(true));
        assert_eq!(health["attempts"], json!(1));
        assert_eq!(health["lastError"], json!("the app isn't compatible"));
        // STATUS carries the refusal and its retry, not only the counts.
        let h = w
            .build_status(1_001)
            .and_then(|s| s.update_health)
            .expect("updateHealth on STATUS");
        assert_eq!(h.terminal, Some(true));
        assert!(h.retry_at_unix.is_some_and(|t| t > 1_001));
        // After the back-off it is tried again.
        let later = now_unix_ms() / 1000 + TERMINAL_RETRY_SECS + 1;
        assert_eq!(w.drain_installs(later).len(), 1);
        w.install_result(&sha_a, "terminal", "still not");

        // The same archive at a new url: tried again now, at the new url.
        issue(&mut w, 2, "https://example.org/a2.apk", &sha_a);
        w.check_self_update(1_002);
        let q = w.drain_installs(1_002);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].url.as_deref(), Some("https://example.org/a2.apk"));

        // A newer archive supersedes it.
        issue(&mut w, 3, "https://example.org/c.apk", &sha_c);
        w.check_self_update(1_003);
        assert!(w.installs.get(&sha_a).is_none(), "the old one is dropped");
        assert!(w.installs.get(&sha_c).is_some());

        // A release takes the queue with it.
        w.apply_release(1_004);
        assert!(w.installs.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The D8 mirror: "" before any charter; once a schedule lands, the view
    /// carries the week lines from the SHARED spine composer.
    #[test]
    fn schedule_view_mirrors_the_week() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No charter yet ⇒ "" (the ward sees "no charter yet", never a guess).
        assert_eq!(w.schedule_view(1_000), "");

        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1, "tz": "Europe/London",
                "weekly": {
                    "mon": [{"start": "07:00", "end": "20:00"}],
                    "tue": [{"start": "07:00", "end": "20:00"}]
                },
                "issuedAt": 1
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000);
        assert!(res.accepted, "schedule clause rejected: {}", res.reason);
        let view: serde_json::Value = serde_json::from_str(&w.schedule_view(1_000)).unwrap();
        let lines = view["lines"].as_array().unwrap();
        assert!(!lines.is_empty(), "week lines must render");
        let joined = lines
            .iter()
            .filter_map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("07:00"),
            "window times must appear: {joined}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The lifeline clause (store_key 9). NUMBERS are fail-closed — no clause
    /// or a malformed body renders none, because the lock screen must never
    /// show a garbage dial string. BREAK-GLASS is deliberately the opposite
    /// (2026-07-29): it is present unless a guardian explicitly turns it off,
    /// so a device that cannot reach the relay is never a device with no way
    /// out. The two live in the same clause and pull in opposite directions on
    /// purpose.
    #[test]
    fn lifeline_clause_exposes_numbers_fail_closed() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No clause ⇒ no CALL buttons, but the escape hatch is still there.
        let none_yet: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(none_yet["numbers"], serde_json::json!([]));
        assert_eq!(none_yet["breakGlass"]["enabled"], serde_json::json!(true));
        assert_eq!(none_yet["breakGlass"]["scope"], serde_json::json!("full"));
        // …and the emergency number: only an explicit `false` hides it.
        assert_eq!(none_yet["emergencyServices"], serde_json::json!(true));

        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 1, "numbers": [
            {"label": "Mum", "number": "+44 7700 900123"},
            {"label": "Dad", "number": "07700 900456"}
        ]}))
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000);
        assert!(res.accepted, "lifeline clause rejected: {}", res.reason);
        let view: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(view["numbers"][0]["label"], "Mum");
        assert_eq!(view["numbers"][1]["number"], "07700 900456");
        // v1 clause ⇒ the emergency number is ON: only an explicit `false`
        // hides it.
        assert_eq!(view["emergencyServices"], serde_json::json!(true));
        // Absent in the clause = off, so a pre-torch family sees no button.
        assert_eq!(view["torch"], serde_json::json!(false));
        // …but break-glass absent = ON. A guardian who set numbers and never
        // considered the escape hatch still leaves their ward one.
        assert_eq!(view["breakGlass"]["enabled"], serde_json::json!(true));

        // A superseding malformed body (USSD smuggle) ⇒ back to NO buttons.
        let ev2 = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 2,
            body: json!({}),
            created_at: 2,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 2, "numbers": [
            {"label": "Mum", "number": "*#06#"}
        ]}))
        .build(&guardian);
        let res2 = w.ingest_clause(&serde_json::to_string(&ev2).unwrap(), 1_000);
        assert!(res2.accepted);
        let broken: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(
            broken["numbers"],
            serde_json::json!([]),
            "invalid numbers must render no call buttons"
        );
        // A clause we refused to trust must not also cost the ward their way
        // out — that would make a malformed lifeline strictly worse than none.
        assert_eq!(broken["breakGlass"]["enabled"], serde_json::json!(true));
        assert_eq!(broken["emergencyServices"], serde_json::json!(true));

        // An explicit `false` is the one thing that hides the emergency number.
        let ev3 = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 3,
            body: json!({}),
            created_at: 3,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 3, "numbers": [
            {"label": "Mum", "number": "07700 900123"}
        ], "emergencyServices": false}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ev3).unwrap(), 1_000)
                .accepted
        );
        let off: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(off["emergencyServices"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The safety net is ON by default, but it is a DEFAULT and not a law: a
    /// guardian who explicitly switches it off gets it switched off. Without
    /// this the MyCharter toggle would be decorative, which is worse than not
    /// offering it.
    #[test]
    fn an_explicit_off_still_removes_the_safety_net() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x53);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ll = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"issuedAt":1,
                     "numbers":[{"label":"Mum","number":"07700900123"}],
                     "breakGlass":{"enabled":false,"scope":"full","durationMinutes":10}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ll).unwrap(), 1_000)
                .accepted
        );

        let res: serde_json::Value =
            serde_json::from_str(&w.break_glass(AFTER_WINDOW as u64)).unwrap();
        assert_eq!(res["allowed"], serde_json::json!(false));
        assert_eq!(res["reason"], serde_json::json!("not-enabled"));
        assert!(w.break_glass.pending_audits().is_empty());

        // …and the shade draws no button for it either.
        let view: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(view["breakGlass"]["enabled"], serde_json::json!(false));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Break-glass: refused when the guardian hasn't enabled it; when they
    /// have, it unlocks IMMEDIATELY (no wire round-trip), spools the loud
    /// audit, survives a restart, and re-locks the moment it expires.
    #[test]
    fn break_glass_unlocks_then_relocks_and_spools_the_audit() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No lifeline clause at all ⇒ the safety net is up anyway (2026-07-29).
        // It used to refuse here, which meant every device nobody had finished
        // configuring had no way out of a lock it could not reach the relay to
        // lift.
        // Taken at IN_WINDOW, four hours before the rest of this test runs, so
        // the ten-minute window it opens is long expired and cannot unlock the
        // schedule-locked device the later assertions depend on.
        let by_default: serde_json::Value =
            serde_json::from_str(&w.break_glass(IN_WINDOW as u64)).unwrap();
        assert_eq!(by_default["allowed"], serde_json::json!(true));
        assert_eq!(by_default["scope"], serde_json::json!("full"));
        // Still loud: an unconfigured escape is audited exactly like a
        // configured one, or it becomes a quiet back door.
        assert!(!w.break_glass.pending_audits().is_empty());
        w.break_glass.clear_audits();

        // A schedule that is CLOSED at AFTER_WINDOW, so the ward is locked.
        let sched = ClauseBuilder {
            kind: charter_proto::ClauseKind::Schedule,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"tz":"Europe/London","issuedAt":1,
                     "weekly":{"mon":[{"start":"16:00","end":"20:00"}]}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&sched).unwrap(), 1_000)
                .accepted
        );

        // The guardian enables break-glass: full scope, 10 minutes.
        let ll = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"issuedAt":1,
                     "numbers":[{"label":"Mum","number":"07700900123"}],
                     "breakGlass":{"enabled":true,"scope":"full","durationMinutes":10}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ll).unwrap(), 1_000)
                .accepted
        );

        // Locked outside the window, before breaking the glass.
        let before = w.tick(None, true, AFTER_WINDOW, None);
        assert!(before[0].locked, "must be schedule-locked to begin with");

        let now = AFTER_WINDOW as u64;
        let res: serde_json::Value = serde_json::from_str(&w.break_glass(now)).unwrap();
        assert_eq!(res["allowed"], serde_json::json!(true));
        assert_eq!(res["scope"], serde_json::json!("full"));
        assert_eq!(res["secsLeft"], serde_json::json!(600));

        // The unlock is immediate and did NOT wait on any network.
        let during = w.tick(None, true, AFTER_WINDOW + 60, None);
        assert!(!during[0].locked, "break-glass must unlock immediately");
        assert_eq!(during[0].reason, "breakglass");

        // Loud: the audit is spooled with the contract's exact tags.
        let pending = w.break_glass.pending_audits();
        assert_eq!(pending.len(), 1, "exactly one audit queued");
        assert!(pending[0].contains(&vec!["outcome".into(), "override".into()]));
        assert!(pending[0].contains(&vec!["op".into(), "unlock.breakglass".into()]));
        assert!(pending[0].contains(&vec!["durationSecs".into(), "600".into()]));
        assert!(
            pending[0].contains(&vec!["at".into(), now.to_string()]),
            "the audit carries the moment the glass was broken"
        );

        // Durable: a restart mid-emergency must not slam the door.
        drop(w);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        assert!(
            !w2.tick(None, true, AFTER_WINDOW + 120, None)[0].locked,
            "the window must survive a restart"
        );

        // Nothing is forgiven, only deferred: expiry re-locks.
        let after = w2.tick(None, true, AFTER_WINDOW + 601, None);
        assert!(after[0].locked, "must re-lock the moment the window ends");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A window that cannot be saved still holds: the unlock takes effect in
    /// memory, survives every tick, and is saved once the disk allows it.
    #[test]
    fn break_glass_holds_when_its_window_cannot_be_saved() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let sched = ClauseBuilder {
            kind: charter_proto::ClauseKind::Schedule,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"tz":"Europe/London","issuedAt":1,
                     "weekly":{"mon":[{"start":"16:00","end":"20:00"}]}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&sched).unwrap(), 1_000)
                .accepted
        );
        assert!(w.tick(None, true, AFTER_WINDOW, None)[0].locked);

        // The window file cannot be written (or read).
        let window_file = base.join("breakglass").join("window.json");
        std::fs::create_dir_all(&window_file).unwrap();
        let res: serde_json::Value =
            serde_json::from_str(&w.break_glass(AFTER_WINDOW as u64)).unwrap();
        assert_eq!(res["allowed"], json!(true));
        for i in 1..=5 {
            let d = w.tick(None, true, AFTER_WINDOW + i * 60, None);
            assert!(!d[0].locked, "tick {i}: the unlock must hold");
            assert_eq!(d[0].reason, "breakglass");
        }
        // The disk heals: the next tick saves it, so a restart keeps it.
        std::fs::remove_dir(&window_file).unwrap();
        assert!(!w.tick(None, true, AFTER_WINDOW + 360, None)[0].locked);
        drop(w);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        assert!(!w2.tick(None, true, AFTER_WINDOW + 420, None)[0].locked);
        assert!(w2.tick(None, true, AFTER_WINDOW + 601, None)[0].locked);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A v2 lifeline clause (5 numbers + emergency entry + break-glass)
    /// surfaces every field to the shade.
    #[test]
    fn lifeline_v2_exposes_emergency_and_break_glass() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::Lifeline,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 1, "numbers": [
            {"label": "Mum", "number": "+44 7700 900123"},
            {"label": "Dad", "number": "07700 900456"},
            {"label": "Nan", "number": "07700 900457"},
            {"label": "Auntie", "number": "07700 900458"},
            {"label": "Neighbour", "number": "07700 900459"}
        ], "emergencyServices": true,
           "torch": true,
           "breakGlass": {"enabled": true, "scope": "full", "durationMinutes": 10}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000)
                .accepted,
            "v2 lifeline clause must be accepted"
        );

        let view: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(view["numbers"].as_array().unwrap().len(), 5);
        assert_eq!(view["emergencyServices"], serde_json::json!(true));
        // The torch reaches the shade's view (Kotlin reads this exact key).
        assert_eq!(view["torch"], serde_json::json!(true));
        assert_eq!(view["breakGlass"]["enabled"], serde_json::json!(true));
        assert_eq!(view["breakGlass"]["scope"], serde_json::json!("full"));
        assert_eq!(view["breakGlass"]["durationMinutes"], serde_json::json!(10));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The tethering clause (store_key 7): default-blocked before any clause;
    /// (docs continue on the original test below)
    #[test]
    fn tethering_clause_drives_mode_and_expires() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // Default-closed: no clause ⇒ blocked.
        assert_eq!(w.tethering_mode(1_000), "blocked");

        // Raw grant until t=2000 — live inside, dead AT the boundary.
        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::Tethering,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 1, "allow": "raw", "until": 2_000}))
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000);
        assert!(res.accepted, "tethering clause rejected: {}", res.reason);
        assert_eq!(w.tethering_mode(1_000), "raw");
        assert_eq!(w.tethering_mode(2_000), "blocked", "grant ends AT until");

        // Superseding filtered grant with no `until` — until revoked.
        let ev2 = ClauseBuilder {
            kind: charter_proto::ClauseKind::Tethering,
            issued_at: 2,
            body: json!({}),
            created_at: 2,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 2, "allow": "filtered"}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ev2).unwrap(), 3_000)
                .accepted
        );
        assert_eq!(w.tethering_mode(1_000_000), "filtered");

        // Revocation: allow none ⇒ blocked again.
        let ev3 = ClauseBuilder {
            kind: charter_proto::ClauseKind::Tethering,
            issued_at: 3,
            body: json!({}),
            created_at: 3,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v": 1, "issuedAt": 3, "allow": "none"}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&ev3).unwrap(), 4_000)
                .accepted
        );
        assert_eq!(w.tethering_mode(5_000), "blocked");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The connections clause (store_key 18): absent is open; each tier the
    /// guardian signs reaches Kotlin as-is; a superseding clause replaces it.
    #[test]
    fn connections_clause_drives_the_posture() {
        use charter_schedule::{BluetoothAccess, ConnectionsPosture, WifiAccess};
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x46);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();

        // No ward yet, then no clause: open, as before the clause existed.
        assert_eq!(w.connections_posture(), Ok(ConnectionsPosture::OPEN));
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        assert_eq!(w.connections_posture(), Ok(ConnectionsPosture::OPEN));

        let send = |w: &mut Warden, issued_at: u64, body: serde_json::Value| {
            let ev = ClauseBuilder {
                kind: charter_proto::ClauseKind::Connections,
                issued_at,
                body: json!({}),
                created_at: issued_at,
                subject: None,
            }
            .subject(ward.pubkey())
            .body(body)
            .build(&guardian);
            w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1_000)
        };

        let res = send(
            &mut w,
            1,
            json!({"v": 1, "issuedAt": 1, "wifi": "secured", "bluetooth": "paired"}),
        );
        assert!(res.accepted, "connections clause rejected: {}", res.reason);
        assert_eq!(
            w.connections_posture(),
            Ok(ConnectionsPosture {
                wifi: WifiAccess::Secured,
                bluetooth: BluetoothAccess::Paired,
            })
        );

        assert!(
            send(
                &mut w,
                2,
                json!({"v": 1, "issuedAt": 2, "wifi": "saved", "bluetooth": "any"}),
            )
            .accepted
        );
        assert_eq!(
            w.connections_posture(),
            Ok(ConnectionsPosture {
                wifi: WifiAccess::Saved,
                bluetooth: BluetoothAccess::Any,
            })
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The debugging clause (store_key 16): default-blocked; an open-ended
    /// allowance reports 0, a time-boxed one reports its `until` and ends AT
    /// it; a revoking clause blocks again.
    #[test]
    fn debugging_clause_drives_until_and_expires() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();

        // No ward yet ⇒ blocked.
        assert_eq!(w.debugging_until(1_000), -1);

        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // Default-closed: no clause ⇒ blocked.
        assert_eq!(w.debugging_until(1_000), -1);

        let send = |w: &mut Warden, issued_at: u64, body: serde_json::Value, now: u64| {
            let ev = ClauseBuilder {
                kind: charter_proto::ClauseKind::Debugging,
                issued_at,
                body: json!({}),
                created_at: issued_at,
                subject: None,
            }
            .subject(ward.pubkey())
            .body(body)
            .build(&guardian);
            w.ingest_clause(&serde_json::to_string(&ev).unwrap(), now)
        };

        // Allowed until t=2000: reports the end, and is dead AT the boundary.
        let res = send(
            &mut w,
            1,
            json!({"v": 1, "issuedAt": 1, "allow": true, "until": 2_000}),
            1_000,
        );
        assert!(res.accepted, "debugging clause rejected: {}", res.reason);
        assert_eq!(w.debugging_until(1_000), 2_000);
        assert_eq!(w.debugging_until(1_999), 2_000);
        assert_eq!(w.debugging_until(2_000), -1, "grant ends AT until");

        // Superseding open-ended allowance — until revoked.
        assert!(
            send(
                &mut w,
                2,
                json!({"v": 1, "issuedAt": 2, "allow": true}),
                3_000
            )
            .accepted
        );
        assert_eq!(w.debugging_until(1_000_000), 0);

        // Revocation: allow false ⇒ blocked again.
        assert!(
            send(
                &mut w,
                3,
                json!({"v": 1, "issuedAt": 3, "allow": false}),
                4_000
            )
            .accepted
        );
        assert_eq!(w.debugging_until(5_000), -1);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The schedule-dependent per-app RULE clause (appRules / store_key 6): a
    /// guardian-signed rule set with a blocked-outright app, an always-allowed
    /// app, and one gated to a Mon 16:00-20:00 window is stored and evaluated
    /// per-tick. The suspension set is EXACTLY the packages Blocked right now —
    /// so the scheduled app joins the set only OUTSIDE its window; an absent
    /// clause suspends nothing (fail-safe).
    #[test]
    fn app_rule_suspensions_are_exactly_the_blocked_now_packages() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No appRules clause yet → nothing to suspend (fail-safe).
        assert!(
            w.app_rule_suspensions(IN_WINDOW).unwrap().is_empty(),
            "no suspensions before any appRules clause"
        );

        // Guardian signs the full rule set for the ward (replace-the-set).
        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::AppRules,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({
            "v": 1,
            "issuedAt": 1,
            "rules": [
                { "pkg": "app.example.block", "blocked": true },
                { "pkg": "app.example.allow", "blocked": false },
                { "pkg": "app.example.sched", "blocked": false,
                  "schedule": after_school_schedule(1) }
            ]
        }))
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        assert!(res.accepted, "appRules clause rejected: {}", res.reason);

        // INSIDE the 16:00-20:00 window (18:00 BST): only the blocked-outright
        // app is suspended — the scheduled app is inside its window (allowed),
        // and the always-allowed app is never touched.
        assert_eq!(
            w.app_rule_suspensions(IN_WINDOW).unwrap(),
            vec!["app.example.block".to_string()],
            "inside the window only the blocked app suspends"
        );

        // AFTER the window (22:00 BST): the scheduled app is now outside its
        // allowed hours, so it joins the blocked app; the allowed app never does.
        assert_eq!(
            w.app_rule_suspensions(AFTER_WINDOW).unwrap(),
            vec![
                "app.example.block".to_string(),
                "app.example.sched".to_string(),
            ],
            "after the window the scheduled app joins the suspend set"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// She must be able to START an audiobook at 2am — the whole distinction
    /// from `listening`, which needs audio already sounding.
    #[test]
    fn always_available_opens_named_apps_but_only_for_the_right_lock() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // No clause yet → nothing opens (fail-closed).
        assert_eq!(
            w.always_available_view(5_000, true, "schedule"),
            r#"{"open":[]}"#,
            "fail closed before any clause"
        );

        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::AlwaysAvailable,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({
            "v": 1,
            "issuedAt": 1,
            "apps": [
                { "pkg": "app.example.book" },
                { "pkg": "app.example.chat", "untilUnix": 5000 }
            ]
        }))
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 1);
        assert!(
            res.accepted,
            "alwaysavailable clause rejected: {}",
            res.reason
        );

        // A schedule lock: both are open while the temporary one is live.
        let v = w.always_available_view(4_999, true, "schedule");
        assert!(v.contains("app.example.book"), "got {v}");
        assert!(v.contains("app.example.chat"), "got {v}");

        // A budget lock exempts exactly the same way.
        assert!(w
            .always_available_view(4_999, true, "budget")
            .contains("app.example.book"));

        // The expiry ends the temporary grant at the instant, with no restart.
        let v = w.always_available_view(5_000, true, "schedule");
        assert!(
            v.contains("app.example.book"),
            "the standing one stands: {v}"
        );
        assert!(
            !v.contains("app.example.chat"),
            "the lapsed one is gone: {v}"
        );

        // Unlocked, and the two locks this clause may never outlive.
        assert_eq!(
            w.always_available_view(4_999, false, "schedule"),
            r#"{"open":[]}"#
        );
        assert_eq!(
            w.always_available_view(4_999, true, "standdown"),
            r#"{"open":[]}"#
        );
        assert_eq!(
            w.always_available_view(4_999, true, "malformed"),
            r#"{"open":[]}"#
        );
        assert_eq!(
            w.always_available_view(4_999, true, "unknown"),
            r#"{"open":[]}"#
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The metering half of always-available (spec 2026-08-03): a tick with
    /// the device schedule-locked, the screen interactive, and the
    /// always-available app in the foreground must credit
    /// `out_of_hours_today_secs` while leaving `used_today` — the budget —
    /// completely untouched. This is the counting/enforcing agreement the
    /// clause exists to keep: a bad night's sleep must never cost her
    /// tomorrow's screen time.
    #[test]
    fn a_tick_with_the_screen_on_and_an_always_available_foreground_app_credits_out_of_hours() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let hex = ward.pubkey().to_hex();

        // A schedule that is CLOSED at AFTER_WINDOW (22:00), so the ward is
        // schedule-locked.
        let sched = ClauseBuilder {
            kind: charter_proto::ClauseKind::Schedule,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"tz":"Europe/London","issuedAt":1,
                     "weekly":{"mon":[{"start":"16:00","end":"20:00"}]}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&sched).unwrap(), 1)
                .accepted
        );

        let always = ClauseBuilder {
            kind: charter_proto::ClauseKind::AlwaysAvailable,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({
            "v": 1,
            "issuedAt": 1,
            "apps": [{ "pkg": "app.example.book" }]
        }))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&always).unwrap(), 1)
                .accepted
        );

        // Establish the ledger with an inert tick first, exactly like the
        // nearest existing accrual tests (`ruled_warden` / `bucket_warden`
        // idiom): the interval a tick credits is since the PRIOR tick, so
        // the very first tick after pairing never accrues anything.
        w.tick(Some(&hex), true, AFTER_WINDOW, Some("app.example.book"));

        let d = w.tick(
            Some(&hex),
            true,
            AFTER_WINDOW + 300,
            Some("app.example.book"),
        );
        assert!(locked(&d), "schedule-closed at 22:00 must stay locked");
        assert_eq!(d[0].reason, "schedule");

        let usage = w.usage.as_ref().expect("ledger established");
        assert_eq!(
            usage.out_of_hours_today_secs(),
            300,
            "the 2am (well, 10pm) audiobook must be metered"
        );
        assert_eq!(
            usage.used_today(AFTER_WINDOW + 300),
            0,
            "the budget must not move for out-of-hours use"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Fix round 1 regression: the unlocked→locked TRANSITION tick (a
    /// schedule window closing mid-tick) must credit its whole elapsed
    /// interval to the BUDGET, never to out-of-hours — even though the
    /// device ends that tick locked with the always-available app in the
    /// foreground. `activity` is classified on the PRIOR lock state (the
    /// same basis `used_today_secs` is credited on) while `decision.locked`
    /// reflects the state AFTER this tick decided; crediting out-of-hours on
    /// `decision.locked` alone double-counted the transition tick's seconds
    /// and could fabricate a whole "night" for a ward who stopped the
    /// instant the lock landed. Pins BOTH sides of the boundary: the
    /// transition tick (must not count) and the very next tick, now locked
    /// at both ends (must count, and must be the first night).
    #[test]
    fn a_transition_tick_credits_the_budget_not_out_of_hours() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let hex = ward.pubkey().to_hex();

        // Schedule: Monday 16:00-20:00 London — open at 19:59, closed at 20:04.
        let sched = ClauseBuilder {
            kind: charter_proto::ClauseKind::Schedule,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({"v":1,"tz":"Europe/London","issuedAt":1,
                     "weekly":{"mon":[{"start":"16:00","end":"20:00"}]}}))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&sched).unwrap(), 1)
                .accepted
        );

        let always = ClauseBuilder {
            kind: charter_proto::ClauseKind::AlwaysAvailable,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({
            "v": 1,
            "issuedAt": 1,
            "apps": [{ "pkg": "app.example.book" }]
        }))
        .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&always).unwrap(), 1)
                .accepted
        );

        // 20:00 BST Monday — the window's close, on the same day as IN_WINDOW
        // (18:00 BST) / AFTER_WINDOW (22:00 BST) above.
        const WINDOW_CLOSE: i64 = IN_WINDOW + 2 * 3600;
        // T0: 19:59, inside the window — establishes the ledger and the
        // PRIOR lock state (unlocked). First tick ever, so elapsed is 0
        // regardless.
        const T0: i64 = WINDOW_CLOSE - 60;
        // T1: 20:04, outside the window — the TRANSITION tick. The interval
        // [T0, T1) was spent ENTIRELY inside the window (unlocked), so
        // `activity` for this tick is Active even though the device is
        // locked by the time the tick decides.
        const T1: i64 = T0 + 300;
        // T2: 20:09, still outside the window — both endpoints of [T1, T2)
        // are locked.
        const T2: i64 = T1 + 300;

        w.tick(Some(&hex), true, T0, Some("app.example.book"));

        let d1 = w.tick(Some(&hex), true, T1, Some("app.example.book"));
        assert!(locked(&d1), "20:04 is outside the 16:00-20:00 window");
        assert_eq!(d1[0].reason, "schedule");
        {
            let usage = w.usage.as_ref().expect("ledger established");
            assert_eq!(
                usage.out_of_hours_today_secs(),
                0,
                "the transition tick's interval was spent unlocked — it must not count"
            );
            assert_eq!(
                usage.out_of_hours_nights_week(),
                0,
                "no night may be fabricated from a tick that ended the moment it locked"
            );
            assert_eq!(
                usage.used_today(T1),
                300,
                "the whole transition interval belongs to the budget"
            );
        }

        let d2 = w.tick(Some(&hex), true, T2, Some("app.example.book"));
        assert!(locked(&d2), "still outside the window");
        {
            let usage = w.usage.as_ref().expect("ledger established");
            assert_eq!(
                usage.out_of_hours_today_secs(),
                300,
                "an interval locked at BOTH ends must be metered"
            );
            assert_eq!(
                usage.out_of_hours_nights_week(),
                1,
                "this genuinely is the first night"
            );
            assert_eq!(
                usage.used_today(T2),
                300,
                "the budget must not move for the out-of-hours interval"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Task 4: `appRules` carrying a `cmdline:` identity (the Linux
    /// JVM-vs-launcher form — meaningless on Android, where an identity IS
    /// the package name and there is no launcher-vs-process ambiguity to
    /// solve) must still VALIDATE, not crash, and not stop the rest of the
    /// rule set from working. `evaluate_app_rules` (charter-schedule, shared
    /// by both platforms) treats `pkg` as opaque data — no shape-branching
    /// keyed on its prefix — so it comes back exactly as authored; it is up
    /// to the CALLER never to hand a `cmdline:` string to a real Android
    /// suspend-by-package-name call, which Kotlin cannot do anyway since no
    /// installed Android package is ever literally named `cmdline:…`.
    #[test]
    fn app_rules_tolerate_a_cmdline_identity_alongside_a_real_package() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder {
            kind: charter_proto::ClauseKind::AppRules,
            issued_at: 1,
            body: json!({}),
            created_at: 1,
            subject: None,
        }
        .subject(ward.pubkey())
        .body(json!({
            "v": 1,
            "issuedAt": 1,
            "rules": [
                { "pkg": "cmdline:net.minecraft.client.main.Main", "blocked": true },
                { "pkg": "app.example.block", "blocked": true },
                { "pkg": "app.example.allow", "blocked": false },
            ]
        }))
        .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        assert!(
            res.accepted,
            "a cmdline: identity must not make the clause malformed: {}",
            res.reason
        );

        // The real package's own rule keeps working exactly as it would
        // alone; the cmdline: entry rides along inertly (Kotlin has no
        // Android package literally named `cmdline:…` to ever suspend).
        let suspensions = w.app_rule_suspensions(IN_WINDOW).unwrap();
        assert!(
            suspensions.contains(&"app.example.block".to_string()),
            "the real package must still be blocked: {suspensions:?}"
        );
        assert!(
            !suspensions.contains(&"app.example.allow".to_string()),
            "the always-allowed package must stay untouched: {suspensions:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The web-content clause (D-web): a guardian-signed blocklist clause
    /// renders to a `DnsFilterPlan` via the SAME evaluator + renderer the
    /// Linux warden uses — forced SafeSearch, the YouTube-moderate rewrite,
    /// and the parent-denied domain all land in the plan.
    #[test]
    fn web_dns_plan_blocklist_forces_safesearch() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder::content(10)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1, "posture": "blocklist", "ageTier": "older",
                "parentDeny": ["bad.example"], "safeSearch": true,
                "youtubeRestrict": "moderate", "issuedAt": 10
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(res.accepted, "content clause rejected: {}", res.reason);

        let out = w.web_dns_plan();
        assert!(!out.is_empty(), "paired ward yields a plan");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["plan"]["mode"], "blocklist");
        assert!(v["plan"]["blockDomains"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "bad.example"));
        assert_eq!(v["plan"]["safeSearch"], true);
        assert!(v["plan"]["rewrites"].as_array().unwrap().iter().any(|r| {
            r["host"] == "www.youtube.com" && r["answer"] == "restrictmoderate.youtube.com"
        }));
        assert!(v["revision"].as_str().unwrap().len() >= 8);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The web clause exactly as the guardian app sends it — `content`, NO
    /// `subject` (the app has no dependant pubkey to give), the body
    /// `contentToGrant` builds — delivered over the relay through the broker.
    /// The broker stores a subject-less `content` clause machine-wide, as the
    /// contract says it is; the DNS plan used to read only the ward's
    /// per-child slot, so this clause was accepted and never enforced
    /// (emulator liveness round, 2026-09-28: `mode=unrestricted` for minutes
    /// after `clausesAccepted=1`, reddit.com resolving).
    #[test]
    fn web_clause_from_the_guardian_app_reaches_the_dns_plan_via_the_broker() {
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        // The broker reads the real clock: stamp everything on wall time.
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let unrestricted = w.web_dns_plan();
        let v: serde_json::Value = serde_json::from_str(&unrestricted).unwrap();
        assert_eq!(v["plan"]["mode"], "unrestricted", "no web clause yet");

        // The guardian app's own wire bytes for "block these sites": the
        // cross-stack content vector its `contentToGrant` is pinned to, re-
        // stamped to wall time. No `.subject(…)`: the app's clause carries
        // none (apps/charter-app `policyToClauses(null, …)`, pinned there).
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../core/crates/charter-testkit/vectors/content/content_clause_vectors.json"
        ))
        .unwrap();
        let mut body = vectors["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "blocklist_block_youtube_allow_wikipedia")
            .expect("blocklist vector")["payload"]
            .clone();
        body["issuedAt"] = json!(t0 - 500);
        let ev = ClauseBuilder::content(t0 - 500).body(body).build(&guardian);
        let wrap = nip59::wrap(
            &Rumor::from_signed_event(&ev),
            &guardian_sk(),
            machine.as_bytes(),
            &WrapRandomness {
                ephemeral_secret: [21u8; 32],
                seal_nonce: [22u8; 32],
                wrap_nonce: [23u8; 32],
                seal_created_at: t0,
                wrap_created_at: t0,
            },
        )
        .expect("wrap");
        mock.inject(wrap);

        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0);
        assert!(r.polled, "reason: {}", r.reason);
        assert_eq!(r.clauses_accepted, 1, "reason: {}", r.reason);

        let mut g = lock.lock().unwrap();
        let w = g.as_mut().unwrap();
        let out = w.web_dns_plan();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["plan"]["mode"], "blocklist", "plan: {out}");
        assert!(v["plan"]["blockDomains"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "youtube.com"));
        assert_eq!(v["plan"]["safeSearch"], true);
        assert_ne!(
            v["revision"],
            serde_json::from_str::<serde_json::Value>(&unrestricted).unwrap()["revision"]
        );

        // A release forgets the web clause too: re-paired, the phone starts
        // unrestricted instead of enforcing the old pairing's web rules.
        w.apply_release(t0);
        w.pair(&uri, t0 - 60).unwrap();
        let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan()).unwrap();
        assert_eq!(
            v["plan"]["mode"], "unrestricted",
            "released web clause lingered"
        );

        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Both homes of the content clause hold one: the newer `issuedAt` wins,
    /// whichever store it is in, and a record whose `issuedAt` cannot be read
    /// wins outright so it fails CLOSED instead of yielding to a looser one.
    #[test]
    fn web_dns_plan_takes_the_newer_content_clause_and_fails_closed_on_garble() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let mode = |w: &Warden| {
            let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan()).unwrap();
            v["plan"]["mode"].as_str().unwrap().to_string()
        };
        let subj = ward.pubkey().to_hex();
        let key = charter_proto::ClauseKind::Content.store_key();

        // Older allowlist in the ward's slot, newer blocklist machine-wide.
        w.child_clauses
            .put_child_clause(
                &subj,
                key,
                10,
                r#"{"v":1,"posture":"allowlist","ageTier":"young","issuedAt":10}"#,
            )
            .unwrap();
        w.machine_clauses
            .put_clause(
                key,
                20,
                r#"{"v":1,"posture":"blocklist","ageTier":"older","issuedAt":20}"#,
            )
            .unwrap();
        assert_eq!(mode(&w), "blocklist");

        // A newer per-ward clause supersedes the machine-wide one.
        w.child_clauses
            .put_child_clause(
                &subj,
                key,
                30,
                r#"{"v":1,"posture":"blocklist","ageTier":"older","revoked":true,"issuedAt":30}"#,
            )
            .unwrap();
        assert_eq!(mode(&w), "unrestricted");

        // A garbled machine-wide record must not be passed over: locked.
        w.machine_clauses.put_clause(key, 40, "not json").unwrap();
        assert_eq!(mode(&w), "locked");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Not paired ⇒ no ward to evaluate a plan for ⇒ "" (fail-closed: Kotlin
    /// applies nothing rather than guessing).
    #[test]
    fn web_dns_plan_unpaired_is_empty() {
        let base = temp_base(concat!(module_path!(), line!()));
        let w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(w.web_dns_plan(), "");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A paused content clause fails CLOSED — the plan locks (block-all)
    /// rather than falling open.
    #[test]
    fn web_dns_plan_paused_locks() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let ev = ClauseBuilder::content(10)
            .subject(ward.pubkey())
            .body(json!({
                "v": 1, "posture": "blocklist", "ageTier": "older",
                "parentDeny": [], "paused": true, "issuedAt": 10
            }))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), 100);
        assert!(res.accepted, "content clause rejected: {}", res.reason);

        let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan()).unwrap();
        assert_eq!(v["plan"]["mode"], "locked");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn forged_clause_from_wrong_signer_is_rejected() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let impostor = TestGuardian::from_seed(0x99);
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        // Signed by the impostor, not the pinned guardian.
        let ev = ClauseBuilder::schedule(1)
            .subject(ward.pubkey())
            .body(after_school_schedule(1))
            .build(&impostor);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), IN_WINDOW as u64);
        assert!(!res.accepted, "forged clause must be rejected");

        // With no accepted charter, the ward is inert (not locked, not enforced).
        let subj = ward.pubkey().to_hex();
        let d = w.tick(Some(&subj), true, AFTER_WINDOW, None);
        assert!(!locked(&d));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stale_issued_at_clause_is_rejected_as_rollback() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();

        let newer = ClauseBuilder::schedule(5)
            .subject(ward.pubkey())
            .body(after_school_schedule(5))
            .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&newer).unwrap(), IN_WINDOW as u64)
                .accepted
        );

        // A clause with a lower issuedAt is a rollback attempt.
        let older = ClauseBuilder::schedule(3)
            .subject(ward.pubkey())
            .body(after_school_schedule(3))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&older).unwrap(), IN_WINDOW as u64);
        assert!(
            !res.accepted,
            "stale issuedAt must be refused: {}",
            res.reason
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unknown_ward_time_left_is_locked_not_unlimited() {
        let base = temp_base(concat!(module_path!(), line!()));
        let w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        // No pairing, no clause → unknown → LOCKED (I10).
        let tl = w.time_left(IN_WINDOW);
        assert!(!tl.known);
        assert!(tl.locked);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- bunker pairing + relay poll (the §3b increment) -------------------

    #[test]
    fn relay_recovery_and_offline_changes_preserve_the_pinned_ward_on_restart() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.trotters.cc&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, 100).unwrap();
        let json = w.pairing.load().unwrap().unwrap();
        let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy.as_object_mut().unwrap().remove("relays_updated_at");
        w.pairing.save(&legacy.to_string()).unwrap();
        let machine = w.signer.pubkey();
        let subject = w.subject;
        drop(w);

        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(
            w.relays,
            std::iter::once("wss://relay.trotters.cc".to_string())
                .chain(charter_transport::relay_config::default_relays())
                .collect::<Vec<_>>()
        );
        assert_eq!(w.subject, subject);
        assert_eq!(w.paired_at, 100);
        let signed = charter_transport::nip59::sign_event_raw(
            &guardian_sk(), charter_primitives::kinds::CHARTER_DEVICE_RELAYS, 200,
            vec![charter_primitives::kinds::marker_tag(), vec!["p".into(), machine.to_hex()]],
            json!({"machine": machine, "relays": ["wss://family.example", "wss://relay.trotters.cc"], "battery": {"screenOffSecs":600,"ordinarySecs":120,"requestBoost":true,"openingBoost":false,"boostSecs":60}}).to_string(),
        ).unwrap();
        let code = serde_json::to_string(&signed).unwrap();
        let state = w.update_relays(&code, 200).unwrap();
        assert_eq!(state.battery.as_ref().unwrap().screen_off_secs, 600);
        let saved = w.pairing.load().unwrap();
        assert!(w.update_relays(&code, 201).is_err());
        assert_eq!(w.pairing.load().unwrap(), saved);
        drop(w);

        let w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(
            w.relays,
            vec!["wss://family.example", "wss://relay.trotters.cc"]
        );
        assert_eq!(w.guardian, Some(guardian.pubkey()));
        assert_eq!(w.subject, subject);
        assert_eq!(w.paired_at, 100);
        assert_eq!(w.pairing_state().battery.unwrap().ordinary_secs, 120);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pair_pins_guardian_from_percent_encoded_bunker_uri_and_survives_restart() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();

        // The EXACT shape older deployed MyCharter builds emit (§5.1): the
        // percent-encoded relay must pin end-to-end on the phone too.
        let uri = format!(
            "bunker://{}?relay=wss%3A%2F%2Frelay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let state = w.pair(&uri, 1_000).expect("pairing pins");
        assert!(state.paired);
        assert_eq!(state.relays, vec!["wss://relay.example".to_string()]);
        let saved = w.pairing.load().unwrap();
        let redirect = uri.replace("relay.example", "ward-controlled.example");
        assert!(w
            .pair(&redirect, 1_001)
            .unwrap_err()
            .contains("signed by your guardian"));
        assert_eq!(
            w.pairing.load().unwrap(),
            saved,
            "a public-key-only link cannot redirect a paired ward"
        );
        // Sole ward defaults to the machine identity (the deployed PWA emits
        // subject-absent clauses; any stable key works, this needs no setup).
        assert_eq!(
            state.subject.as_deref(),
            Some(w.machine_pubkey_hex().as_str())
        );

        // Pin-once: a different guardian is refused.
        let other = TestGuardian::from_seed(0x22);
        let uri2 = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            other.pubkey().to_hex()
        );
        assert!(w.pair(&uri2, 2_000).is_err());

        // A normie-facing error for a non-bunker paste.
        let err = w.pair("https://nope", 2_000).unwrap_err();
        assert!(err.contains("bunker://"), "friendly text, got: {err}");

        // The full pairing (incl. relays) survives a warden restart.
        drop(w);
        let w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let s2 = w2.pairing_state();
        assert!(s2.paired);
        assert_eq!(
            s2.guardian.as_deref(),
            Some(guardian.pubkey().to_hex().as_str())
        );
        assert_eq!(s2.relays, vec!["wss://relay.example".to_string()]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn poll_once_unpaired_reports_not_paired() {
        let base = temp_base(concat!(module_path!(), line!()));
        let w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, IN_WINDOW as u64);
        assert!(!r.polled);
        assert_eq!(r.reason, "not paired");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole §3b loop, headless: the guardian gift-wraps a signed clause to
    /// the machine over an in-memory relay; `poll_once` pulls, authenticates,
    /// and stores it; the next tick enforces it; and a STATUS wrap comes back
    /// that only the guardian can open.
    #[test]
    fn poll_once_ingests_wrapped_clause_enforces_and_emits_status() {
        use charter_primitives::kinds::{CHARTER_DEVICE_STATUS, GIFT_WRAP};
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, IN_WINDOW as u64 - 100).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();

        // Guardian-side: sign a PAUSED schedule (locks immediately), subject
        // ABSENT — exactly what the deployed PWA emits for a Stage-0 child —
        // and gift-wrap it to the machine on the shared in-memory relay.
        // Issued after the pairing, as the guardian's app sends it: one from
        // before it would be refused by the pairing floor.
        let issued = IN_WINDOW as u64 - 50;
        let ev = ClauseBuilder::schedule(issued)
            .body(json!({
                "v": 1, "tz": "Europe/London", "paused": true,
                "weekly": {}, "issuedAt": issued
            }))
            .build(&guardian);
        let rumor = Rumor::from_signed_event(&ev);
        let wrap = nip59::wrap(
            &rumor,
            &guardian_sk(),
            machine.as_bytes(),
            &WrapRandomness {
                ephemeral_secret: [7u8; 32],
                seal_nonce: [8u8; 32],
                wrap_nonce: [9u8; 32],
                seal_created_at: IN_WINDOW as u64,
                wrap_created_at: IN_WINDOW as u64,
            },
        )
        .expect("wrap builds");
        let mock = MockRelayTransport::new();
        mock.inject(wrap);

        // Device-side: drive the poll over the injected mock relay.
        let relay = crate::relay::BlockingRelay::new(
            mock.clone(),
            *w.machine_sk.clone().expect("machine key"),
            guardian.pubkey(),
            vec!["wss://relay.example".into()],
        )
        .unwrap();
        w.inject_relay(std::sync::Arc::new(relay));
        let lock = Mutex::new(Some(w));

        let r = poll_once_locked(&lock, IN_WINDOW as u64);
        assert!(r.polled);
        assert_eq!(r.clauses_seen, 1, "reason: {}", r.reason);
        assert_eq!(r.clauses_accepted, 1);
        assert!(r.status_emitted, "the STATUS heartbeat must beat");
        // The emitted STATUS reports this build's versionCode (#44) — 20 is
        // what every test Warden::init passes.
        {
            let g = lock.lock().unwrap();
            let last = g.as_ref().unwrap().last_status_for_tests();
            assert_eq!(last.and_then(|s| s.app_version_code), Some(20));
        }

        // The stored clause now enforces: paused ⇒ locked, charter configured.
        let (subj, d) = {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let subj = w.pairing_state().subject.unwrap();
            let d = w.tick(Some(&subj), true, IN_WINDOW, None);
            (subj, d)
        };
        let _ = subj;
        assert!(locked(&d), "paused schedule must lock");
        assert!(configured(&d));

        // Idempotent re-poll: the same wrap re-delivered is a rollback no-op,
        // and the unchanged state within the heartbeat window emits nothing.
        let r2 = poll_once_locked(&lock, IN_WINDOW as u64 + 5);
        assert_eq!(r2.clauses_seen, 1);
        assert_eq!(r2.clauses_accepted, 0, "re-delivery must not re-store");
        assert!(!r2.status_emitted, "no state change, within heartbeat");

        // The STATUS wrap on the relay opens ONLY for the guardian and carries
        // the machine + locked state (numbers/enums only — no PII fields).
        let status_wrap = {
            let all = futures_events(&mock);
            all.into_iter()
                .filter(|e| e.kind == GIFT_WRAP)
                .rfind(|e| {
                    e.tags.iter().any(|t| {
                        t.first().map(|k| k == "p").unwrap_or(false)
                            && t.get(1) == Some(&guardian.pubkey().to_hex())
                    })
                })
                .expect("a STATUS wrap addressed to the guardian")
        };
        let (status_rumor, seal_author) = nip59::unwrap_with_author(
            &status_wrap,
            &guardian_sk(),
            IN_WINDOW as u64,
            nip59::MAX_JITTER_SECS,
        )
        .expect("guardian can open it");
        assert_eq!(status_rumor.kind, CHARTER_DEVICE_STATUS);
        assert_eq!(seal_author, machine);
        let payload: serde_json::Value = serde_json::from_str(&status_rumor.content).unwrap();
        assert_eq!(payload["machine"], machine.to_hex());
        assert_eq!(payload["locked"], true);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The emergency-call button reports to the guardian: one journaled
    /// `call.emergency` audit with the exact tags and the press time, from a
    /// paired device; nothing at all from an unpaired one.
    #[test]
    fn emergency_call_used_spools_the_exact_audit_only_when_paired() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();

        // Unpaired: no guardian to tell, so nothing is journaled.
        let none: serde_json::Value =
            serde_json::from_str(&w.emergency_call_used(IN_WINDOW as u64)).unwrap();
        assert_eq!(none["ok"], json!(false));
        assert_eq!(none["reason"], json!("not-paired"));
        assert!(w.break_glass.pending_audits().is_empty());

        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let now = IN_WINDOW as u64;
        assert_eq!(w.emergency_call_used(now), r#"{"ok":true}"#);
        let pending = w.break_glass.pending_audits();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0],
            vec![
                vec!["outcome".to_string(), "override".to_string()],
                vec!["op".to_string(), "call.emergency".to_string()],
                vec!["at".to_string(), now.to_string()],
            ]
        );
        // It is only a report: no unlock window opens.
        assert!(w.break_glass.window().is_none());
        assert!(!w.break_glass_open(now));

        // Two presses are two journal entries (the guardian folds by `at`).
        assert_eq!(w.emergency_call_used(now + 30), r#"{"ok":true}"#);
        assert_eq!(w.break_glass.pending_audits().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A relay serves newest first: the own clause path files the clauses of
    /// one read oldest first, so each is taken in the order issued.
    #[test]
    fn the_own_clause_path_files_a_read_oldest_first() {
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        for (seed, issued) in [(3u8, t0 - 10), (5u8, t0 - 50)] {
            let ev = ClauseBuilder::budget(issued).build(&guardian);
            let wrap = nip59::wrap(
                &Rumor::from_signed_event(&ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed ^ 0x11; 32],
                    wrap_nonce: [seed ^ 0x22; 32],
                    seal_created_at: issued,
                    wrap_created_at: issued,
                },
            )
            .expect("wrap");
            mock.inject(wrap);
        }
        let relay = crate::relay::BlockingRelay::new(
            mock,
            *w.machine_sk.clone().expect("machine key"),
            guardian.pubkey(),
            vec!["wss://relay.example".into()],
        )
        .unwrap();
        w.inject_relay(std::sync::Arc::new(relay));
        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0);
        assert_eq!(r.clauses_seen, 2, "reason: {}", r.reason);
        assert_eq!(
            r.clauses_accepted, 2,
            "the older one is not refused as stale"
        );
        let g = lock.lock().unwrap();
        let w = g.as_ref().unwrap();
        let subj = w.subject.unwrap().to_hex();
        assert_eq!(
            w.child_clauses
                .highest_issued_at(&subj, charter_proto::ClauseKind::Budget.store_key())
                .unwrap(),
            Some(t0 - 10),
            "the newest is in force"
        );
        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A relay that serves like the mock but says whether its window was read
    /// to the end, as a paging relay that hit its ceiling would.
    #[derive(Clone)]
    struct WindowRelay {
        inner: charter_sys::relay::MockRelayTransport,
        complete: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// What it reports as still owed (`RelayTransport::owed_floor`).
        owed: std::sync::Arc<Mutex<Option<u64>>>,
    }

    #[async_trait::async_trait]
    impl charter_sys::relay::RelayTransport for WindowRelay {
        async fn publish(
            &self,
            relays: &[charter_sys::relay::RelayUrl],
            ev: NostrEvent,
        ) -> Vec<(
            charter_sys::relay::RelayUrl,
            charter_sys::relay::PublishOutcome,
        )> {
            self.inner.publish(relays, ev).await
        }
        async fn query(
            &self,
            relays: &[charter_sys::relay::RelayUrl],
            filter: charter_sys::relay::Filter,
        ) -> Result<Vec<NostrEvent>, charter_sys::relay::RelayIoError> {
            self.inner.query(relays, filter).await
        }
        async fn query_window(
            &self,
            relays: &[charter_sys::relay::RelayUrl],
            filter: charter_sys::relay::Filter,
        ) -> Result<charter_sys::relay::WindowRead, charter_sys::relay::RelayIoError> {
            Ok(charter_sys::relay::WindowRead {
                events: self.inner.query(relays, filter).await?,
                complete: self.complete.load(std::sync::atomic::Ordering::SeqCst),
                flooded: Vec::new(),
            })
        }
        fn owed_floor(&self) -> Option<u64> {
            *self.owed.lock().unwrap()
        }
    }

    /// The poll's `since` moves only past a window read to the end, for the
    /// warden's own read and the broker's alike, and the warden's survives a
    /// restart.
    #[test]
    fn the_poll_cursor_moves_only_on_a_complete_read_and_survives_a_restart() {
        use charter_transport::nip59::{poll_since, CLAUSE_WRAP_MAX_AGE_SECS, MAX_JITTER_SECS};
        use std::sync::atomic::{AtomicBool, Ordering};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 100).unwrap();
        let complete = std::sync::Arc::new(AtomicBool::new(false));
        w.wire_test_relay(WindowRelay {
            inner: charter_sys::relay::MockRelayTransport::new(),
            complete: complete.clone(),
            owed: Default::default(),
        })
        .unwrap();
        let lock = Mutex::new(Some(w));
        // The broker's cursor is on its own clock: wide while unread.
        let broker_cursor = |lock: &Mutex<Option<Warden>>| {
            let g = lock.lock().unwrap();
            g.as_ref().unwrap().broker.as_ref().unwrap().cursor()
        };
        let wide = |c: u64| c + CLAUSE_WRAP_MAX_AGE_SECS < t0 + 3_600;

        assert!(poll_once_locked(&lock, t0).polled);
        {
            let g = lock.lock().unwrap();
            assert_eq!(g.as_ref().unwrap().last_ok_poll, None, "not read through");
        }
        assert!(
            wide(broker_cursor(&lock)),
            "the broker keeps the window too"
        );
        assert_eq!(load_poll_cursor(&base), None);

        complete.store(true, Ordering::SeqCst);
        assert!(poll_once_locked(&lock, t0 + 15).polled);
        {
            let g = lock.lock().unwrap();
            assert_eq!(g.as_ref().unwrap().last_ok_poll, Some(t0 + 15));
        }
        assert!(!wide(broker_cursor(&lock)), "the broker moved on");
        assert_eq!(load_poll_cursor(&base), Some(t0 + 15));

        complete.store(false, Ordering::SeqCst);
        assert!(poll_once_locked(&lock, t0 + 30).polled);
        {
            let g = lock.lock().unwrap();
            assert_eq!(g.as_ref().unwrap().last_ok_poll, Some(t0 + 15), "held");
        }

        // A restart keeps it: the next read looks back the jitter window,
        // not the whole clause lookback.
        drop(lock);
        let w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(w2.last_ok_poll, Some(t0 + 15));
        assert_eq!(
            poll_since(t0 + 30, w2.last_ok_poll),
            t0 + 30 - MAX_JITTER_SECS
        );
        drop(w2);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A paired warden over a [`WindowRelay`], with its switches.
    #[allow(clippy::type_complexity)]
    fn window_warden(
        base: &Path,
        t0: u64,
    ) -> (
        Mutex<Option<Warden>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<Mutex<Option<u64>>>,
    ) {
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, t0 - 100).unwrap();
        let complete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let owed = std::sync::Arc::new(Mutex::new(None));
        w.wire_test_relay(WindowRelay {
            inner: charter_sys::relay::MockRelayTransport::new(),
            complete: complete.clone(),
            owed: owed.clone(),
        })
        .unwrap();
        (Mutex::new(Some(w)), complete, owed)
    }

    /// What a relay still owes lives in memory: the kept cursor is no later
    /// than its oldest second, written as soon as it falls behind, so a
    /// restart looks back far enough to ask for it again.
    #[test]
    fn the_poll_cursor_kept_is_no_later_than_what_a_relay_still_owes() {
        use charter_transport::nip59::{poll_since, CLAUSE_WRAP_MAX_AGE_SECS};
        use std::sync::atomic::Ordering;
        let base = temp_base(concat!(module_path!(), line!()));
        let t0 = now_unix_ms() / 1000;
        let (lock, complete, owed) = window_warden(&base, t0);
        assert!(poll_once_locked(&lock, t0).polled);
        assert_eq!(load_poll_cursor(&base), Some(t0));

        // An incomplete round: a relay owes from three days back.
        complete.store(false, Ordering::SeqCst);
        *owed.lock().unwrap() = Some(t0 - 3 * 86_400);
        assert!(poll_once_locked(&lock, t0 + 30).polled);
        assert_eq!(load_poll_cursor(&base), Some(t0 - 3 * 86_400));

        drop(lock);
        let w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(
            poll_since(t0 + 60, w2.last_ok_poll),
            t0 + 60 - CLAUSE_WRAP_MAX_AGE_SECS
        );
        drop(w2);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A cursor kept while the clock ran fast, the clock put right, polls
    /// going on, then a restart after the old cursor: it looks back 30 days.
    #[test]
    fn a_poll_cursor_kept_ahead_does_not_outlive_the_clock_fix() {
        use charter_transport::nip59::{poll_since, CLAUSE_WRAP_MAX_AGE_SECS};
        use std::sync::atomic::Ordering;
        let base = temp_base(concat!(module_path!(), line!()));
        let t0 = now_unix_ms() / 1000;
        let ahead = t0 + 5 * 86_400;
        let (lock, complete, _) = window_warden(&base, t0);
        assert!(poll_once_locked(&lock, ahead).polled);
        assert_eq!(load_poll_cursor(&base), Some(ahead));

        // Put right; the polls since do not read their window in full.
        complete.store(false, Ordering::SeqCst);
        assert!(poll_once_locked(&lock, t0 + 60).polled);
        assert!(poll_once_locked(&lock, t0 + 120).polled);
        {
            let g = lock.lock().unwrap();
            assert_eq!(g.as_ref().unwrap().last_ok_poll, None);
        }
        assert_eq!(load_poll_cursor(&base), None);

        drop(lock);
        let w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert_eq!(
            poll_since(ahead + 10, w2.last_ok_poll),
            ahead + 10 - CLAUSE_WRAP_MAX_AGE_SECS
        );
        drop(w2);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An emergency-call audit journaled while the relays are down is built
    /// once, like the break-glass one: however many rounds it waits, the link
    /// is offered one wrap and every relay retry is that same event.
    #[test]
    fn a_journaled_emergency_call_audit_is_one_wrap_however_many_rounds_it_waits() {
        use charter_link::{LocalOffer, LocalSink};
        use charter_primitives::kinds::CHARTER_DEVICE_AUDIT;
        use charter_sys::relay::MockRelayTransport;
        use std::sync::Arc;

        struct Offers(Mutex<Vec<LocalOffer>>);
        impl LocalSink for Offers {
            fn offer(&self, o: LocalOffer) {
                self.0.lock().unwrap().push(o);
            }
        }

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let sink = Arc::new(Offers(Mutex::new(Vec::new())));
        let relays = vec!["wss://relay.example".to_string()];

        let down = MockRelayTransport::new().with_failing_relay("wss://relay.example");
        let relay = crate::relay::BlockingRelay::new(down, sk, guardian.pubkey(), relays.clone())
            .unwrap()
            .with_local_sink(Some(sink.clone() as Arc<dyn LocalSink>));
        w.inject_relay(Arc::new(relay));
        assert_eq!(w.emergency_call_used(t0), r#"{"ok":true}"#);
        let lock = Mutex::new(Some(w));

        for round in 0..4u64 {
            assert!(poll_once_locked(&lock, t0 + 15 * round).polled);
        }
        let offered: Vec<LocalOffer> = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.inner_kind == CHARTER_DEVICE_AUDIT)
            .cloned()
            .collect();
        assert_eq!(offered.len(), 1, "one link-outbox entry for one press");
        let spooled = {
            let g = lock.lock().unwrap();
            g.as_ref().unwrap().break_glass.entries()
        };
        assert_eq!(spooled.len(), 1, "still journaled: no relay took it");
        assert_eq!(
            spooled[0].wrap.as_ref().map(|w| w.id),
            Some(offered[0].wrap.id),
            "the journaled wrap is the one the link was offered"
        );
        assert!(spooled[0]
            .tags
            .contains(&vec!["at".to_string(), t0.to_string()]));

        // The relays come back: the same wrap is published once and the
        // journal drains.
        let up = MockRelayTransport::new();
        let relay = crate::relay::BlockingRelay::new(up.clone(), sk, guardian.pubkey(), relays)
            .unwrap()
            .with_local_sink(Some(sink.clone() as Arc<dyn LocalSink>));
        lock.lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .inject_relay(Arc::new(relay));
        assert!(poll_once_locked(&lock, t0 + 60).polled);
        let published: Vec<_> = futures_events(&up)
            .into_iter()
            .filter(|e| e.id == offered[0].wrap.id)
            .collect();
        assert_eq!(published.len(), 1, "exactly one wrap reaches the relays");
        assert!(lock
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .break_glass
            .entries()
            .is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// L4: a guardian's release makes one best-effort publish of every held
    /// audit, to the guardian doing the releasing (a held wrap as it is, one
    /// with none built for the pairing still in place), then clears the spool,
    /// so none of it can reach the next guardian. A relay that refuses, or no
    /// relay at all, still clears it.
    #[test]
    fn a_release_publishes_the_held_audits_once_then_clears_the_spool() {
        use charter_sys::relay::MockRelayTransport;
        use std::sync::Arc;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let relays = vec!["wss://relay.example".to_string()];
        let up = MockRelayTransport::new();
        let relay = Arc::new(
            crate::relay::BlockingRelay::new(up.clone(), sk, guardian.pubkey(), relays).unwrap(),
        );
        w.inject_relay(relay.clone());

        // One press already journaled with its wrap (offline earlier), one not
        // yet built.
        assert_eq!(w.emergency_call_used(t0), r#"{"ok":true}"#);
        let held = w.break_glass.wraps_to_publish(
            t0,
            w.guardian_hex().as_deref(),
            |tags| relay.build_audit_wrap(tags.to_vec(), t0),
            |_| {},
        );
        assert_eq!(held.len(), 1);
        assert_eq!(w.emergency_call_used(t0 + 5), r#"{"ok":true}"#);
        assert_eq!(w.break_glass.entries().len(), 2);
        assert!(futures_events(&up).is_empty());

        w.apply_release(t0 + 10);
        assert!(!w.pairing_state().paired);
        // The publish runs on a detached thread (W9): wait for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while futures_events(&up).len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let sent = futures_events(&up);
        assert_eq!(sent.len(), 2, "both audits published once");
        assert!(
            sent.iter().any(|e| e.id == held[0].id),
            "the held wrap went out verbatim"
        );
        assert!(
            w.break_glass.entries().is_empty(),
            "nothing is left for the next guardian"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// S4: a release over a spool that cannot be read sets it aside instead of
    /// leaving it, so a press made under the old guardian cannot be sent to the
    /// next one after a re-pair. Even if the spool were still there (a failed
    /// set-aside and removal), its entries are stamped for the old guardian and
    /// `wraps_to_publish` refuses them for the new one.
    #[cfg(unix)]
    #[test]
    fn a_release_over_an_unreadable_spool_never_leaks_to_the_next_guardian() {
        use charter_sys::relay::MockRelayTransport;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let base = temp_base(concat!(module_path!(), line!()));
        let old = TestGuardian::new();
        let next = TestGuardian::from_seed(0x77);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = |g: &TestGuardian| {
            format!(
                "bunker://{}?relay=wss://relay.example&kind=charter",
                g.pubkey().to_hex()
            )
        };
        let t0 = IN_WINDOW as u64;
        w.pair(&uri(&old), t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let relays = vec!["wss://relay.example".to_string()];
        let up = MockRelayTransport::new();
        w.inject_relay(Arc::new(
            crate::relay::BlockingRelay::new(up.clone(), sk, old.pubkey(), relays).unwrap(),
        ));
        assert_eq!(w.emergency_call_used(t0), r#"{"ok":true}"#);
        let spool = w.break_glass.spool_path();
        let journal = std::fs::read(&spool).unwrap();
        assert!(
            String::from_utf8_lossy(&journal).contains(&old.pubkey().to_hex()),
            "the press is stamped with the guardian it was made under"
        );

        // The spool becomes unreadable (EACCES; skipped where it still reads,
        // as for root).
        std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&spool).is_ok() {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        w.apply_release(t0 + 10);
        assert!(!spool.exists(), "the release did not leave it in place");
        assert!(
            std::fs::read_dir(spool.parent().unwrap())
                .unwrap()
                .flatten()
                .any(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with("pending-audits.json.released-")),
            "it was set aside, not lost"
        );

        // Re-paired to a different guardian: nothing is left to send.
        w.pair(&uri(&next), t0 + 20).unwrap();
        assert_eq!(w.guardian_hex(), Some(next.pubkey().to_hex()));
        let wraps = w.break_glass.wraps_to_publish(
            t0 + 30,
            w.guardian_hex().as_deref(),
            |_| panic!("nothing to build for the next guardian"),
            |_| panic!("nothing to offer to the next guardian"),
        );
        assert!(wraps.is_empty());

        // Defence in depth: were the old spool still in place (neither the
        // set-aside nor the removal worked), its stamped press is refused.
        std::fs::write(&spool, &journal).unwrap();
        let wraps = w.break_glass.wraps_to_publish(
            t0 + 40,
            w.guardian_hex().as_deref(),
            |_| panic!("the old guardian's press is never built for the next one"),
            |_| panic!("nor offered"),
        );
        assert!(wraps.is_empty());
        assert!(w.break_glass.entries().is_empty(), "and it is dropped");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// S3: `break_glass` says whether the audit reached the journal, so the
    /// shade does not tell the ward their guardian has been told when it has
    /// not. The unlock itself never depends on it.
    #[test]
    fn break_glass_says_whether_it_was_journaled() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x45);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let now = IN_WINDOW as u64;

        let ok: serde_json::Value = serde_json::from_str(&w.break_glass(now)).unwrap();
        assert_eq!(
            ok,
            json!({"allowed": true, "scope": "full", "secsLeft": 600, "journaled": true})
        );
        assert_eq!(w.break_glass.pending_audits().len(), 1);
        assert!(
            w.break_glass.entries()[0].guardian.as_deref() == Some(&guardian.pubkey().to_hex()),
            "stamped with the guardian"
        );
        w.break_glass.clear_audits();

        // The spool cannot be read: the unlock still happens, the journal
        // refuses, and the answer says so.
        let spool = w.break_glass.spool_path();
        std::fs::create_dir_all(&spool).unwrap();
        let bad: serde_json::Value = serde_json::from_str(&w.break_glass(now + 5)).unwrap();
        assert_eq!(bad["allowed"], json!(true));
        assert_eq!(bad["journaled"], json!(false));
        assert!(
            w.break_glass.window().is_some(),
            "the glass is broken anyway"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A relay whose publish never answers and whose queries are unreachable.
    #[derive(Clone)]
    struct HangRelay;

    #[async_trait::async_trait]
    impl charter_sys::relay::RelayTransport for HangRelay {
        async fn publish(
            &self,
            _relays: &[charter_sys::relay::RelayUrl],
            _ev: NostrEvent,
        ) -> Vec<(
            charter_sys::relay::RelayUrl,
            charter_sys::relay::PublishOutcome,
        )> {
            std::future::pending().await
        }
        async fn query(
            &self,
            _relays: &[charter_sys::relay::RelayUrl],
            _filter: charter_sys::relay::Filter,
        ) -> Result<Vec<NostrEvent>, charter_sys::relay::RelayIoError> {
            Err(charter_sys::relay::RelayIoError::Unreachable(
                "no route".into(),
            ))
        }
    }

    /// An ask sent to a relay that never answers holds the warden lock only
    /// to validate it: ticks and the emergency unlock are not kept waiting.
    #[test]
    fn an_ask_does_not_hold_the_warden_lock_across_the_publish() {
        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, IN_WINDOW as u64 - 100).unwrap();
        w.wire_test_relay(HangRelay).unwrap();
        let lock = std::sync::Arc::new(Mutex::new(Some(w)));
        let sender = lock.clone();
        std::thread::spawn(move || {
            let _ = submit_request_locked(
                &sender,
                "time.extend",
                "{\"minutesRequested\":30,\"reason\":\"\",\"limitHit\":\"budget\"}",
            );
        });
        // Give the send time to reach the publish that never answers.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut free = false;
        while std::time::Instant::now() < deadline {
            if lock.try_lock().is_ok() {
                free = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(free, "the warden lock is free while the ask is in flight");
    }

    /// W9 + W10: a release never waits under the warden lock for a relay that
    /// does not answer: `apply_release` returns promptly, the spool is cleared
    /// at once, and every held audit (one already wrapped, one not yet built)
    /// was offered to the local link before the pairing closed, so the retire
    /// grace can carry it over the LAN.
    #[test]
    fn a_release_does_not_wait_for_a_silent_relay_and_offers_the_audits_to_the_link() {
        use charter_link::{LocalOffer, LocalSink};
        use charter_primitives::kinds::CHARTER_DEVICE_AUDIT;
        use std::sync::Arc;

        struct Offers(Mutex<Vec<LocalOffer>>);
        impl LocalSink for Offers {
            fn offer(&self, o: LocalOffer) {
                self.0.lock().unwrap().push(o);
            }
        }

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let relays = vec!["wss://relay.example".to_string()];
        let sink = Arc::new(Offers(Mutex::new(Vec::new())));
        let relay = Arc::new(
            crate::relay::BlockingRelay::new(HangRelay, sk, guardian.pubkey(), relays)
                .unwrap()
                .with_local_sink(Some(sink.clone() as Arc<dyn LocalSink>)),
        );
        w.inject_relay(relay.clone());

        assert_eq!(w.emergency_call_used(t0), r#"{"ok":true}"#);
        let held = w.break_glass.wraps_to_publish(
            t0,
            w.guardian_hex().as_deref(),
            |tags| relay.build_audit_wrap(tags.to_vec(), t0),
            |_| {},
        );
        assert_eq!(held.len(), 1);
        assert_eq!(w.emergency_call_used(t0 + 5), r#"{"ok":true}"#);
        assert_eq!(w.break_glass.entries().len(), 2);

        let started = std::time::Instant::now();
        w.apply_release(t0 + 10);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the release must not wait for the relay (took {:?})",
            started.elapsed()
        );
        assert!(w.break_glass.entries().is_empty(), "cleared at once");
        let offered: Vec<NostrEvent> = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.inner_kind == CHARTER_DEVICE_AUDIT)
            .map(|o| o.wrap.clone())
            .collect();
        assert_eq!(offered.len(), 2, "both held audits offered to the link");
        assert!(
            offered.iter().any(|e| e.id == held[0].id),
            "the already-built wrap is offered as it is"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// L4: a release with no relay, or one that takes nothing, still clears
    /// the spool; and a release with nothing held is a no-op.
    #[test]
    fn a_release_clears_the_spool_even_when_nothing_can_be_sent() {
        use charter_sys::relay::MockRelayTransport;
        use std::sync::Arc;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let relays = vec!["wss://relay.example".to_string()];

        let down = MockRelayTransport::new().with_failing_relay("wss://relay.example");
        let relay = crate::relay::BlockingRelay::new(down, sk, guardian.pubkey(), relays).unwrap();
        w.inject_relay(Arc::new(relay));
        assert_eq!(w.emergency_call_used(t0), r#"{"ok":true}"#);
        w.apply_release(t0 + 1);
        assert!(w.break_glass.entries().is_empty(), "a refused publish");

        w.pair(&uri, t0 + 2).unwrap();
        assert_eq!(w.emergency_call_used(t0 + 3), r#"{"ok":true}"#);
        w.relay = None;
        w.apply_release(t0 + 4);
        assert!(w.break_glass.entries().is_empty(), "no relay");

        // Nothing held: nothing happens, and it does not matter that there
        // is no relay.
        w.apply_release(t0 + 5);
        assert!(w.break_glass.entries().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A break-glass audit journaled while the relays are down is built
    /// ONCE: however many poll rounds it waits, the local link is offered one
    /// wrap and every relay retry is that same event. (Rebuilding it per
    /// round put a new wrap in the link outbox every ~15 s, and the guardian
    /// raised a fresh "override" alert for each.)
    #[test]
    fn a_journaled_break_glass_audit_is_one_wrap_however_many_rounds_it_waits() {
        use charter_link::{LocalOffer, LocalSink};
        use charter_primitives::kinds::CHARTER_DEVICE_AUDIT;
        use charter_sys::relay::MockRelayTransport;
        use std::sync::Arc;

        struct Offers(Mutex<Vec<LocalOffer>>);
        impl LocalSink for Offers {
            fn offer(&self, o: LocalOffer) {
                self.0.lock().unwrap().push(o);
            }
        }

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0 - 100).unwrap();
        let sk = *w.machine_sk.clone().expect("machine key");
        let sink = Arc::new(Offers(Mutex::new(Vec::new())));
        let relays = vec!["wss://relay.example".to_string()];

        // Every relay refuses.
        let down = MockRelayTransport::new().with_failing_relay("wss://relay.example");
        let relay = crate::relay::BlockingRelay::new(down, sk, guardian.pubkey(), relays.clone())
            .unwrap()
            .with_local_sink(Some(sink.clone() as Arc<dyn LocalSink>));
        w.inject_relay(Arc::new(relay));
        let res: serde_json::Value = serde_json::from_str(&w.break_glass(t0)).unwrap();
        assert_eq!(res["allowed"], json!(true));
        let lock = Mutex::new(Some(w));

        for round in 0..4u64 {
            assert!(poll_once_locked(&lock, t0 + 15 * round).polled);
        }
        let audits = |sink: &Offers| -> Vec<LocalOffer> {
            sink.0
                .lock()
                .unwrap()
                .iter()
                .filter(|o| o.inner_kind == CHARTER_DEVICE_AUDIT)
                .cloned()
                .collect()
        };
        let offered = audits(&sink);
        assert_eq!(offered.len(), 1, "one link-outbox entry for one override");
        let spooled = {
            let g = lock.lock().unwrap();
            g.as_ref().unwrap().break_glass.entries()
        };
        assert_eq!(spooled.len(), 1, "still journaled: no relay took it");
        assert_eq!(
            spooled[0].wrap.as_ref().map(|w| w.id),
            Some(offered[0].wrap.id),
            "the journaled wrap is the one the link was offered"
        );

        // The relays come back: the SAME wrap is published, not a new one,
        // and the link is not offered it again.
        let up = MockRelayTransport::new();
        let relay = crate::relay::BlockingRelay::new(up.clone(), sk, guardian.pubkey(), relays)
            .unwrap()
            .with_local_sink(Some(sink.clone() as Arc<dyn LocalSink>));
        lock.lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .inject_relay(Arc::new(relay));
        assert!(poll_once_locked(&lock, t0 + 60).polled);
        assert!(
            futures_events(&up)
                .iter()
                .any(|e| e.id == offered[0].wrap.id),
            "the relays get the journaled wrap verbatim"
        );
        assert!(lock
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .break_glass
            .entries()
            .is_empty());
        assert_eq!(audits(&sink).len(), 1, "no second offer");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// QR onboarding: a `token` in the scanned URI rides STATUS only within
    /// the post-pairing window, so the guardian app can match its own QR.
    #[test]
    fn pair_token_rides_status_within_window_then_expires() {
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter&token=t0k3n42",
            guardian.pubkey().to_hex()
        );
        let t0 = IN_WINDOW as u64;
        w.pair(&uri, t0).unwrap();

        let mock = MockRelayTransport::new();
        let relay = crate::relay::BlockingRelay::new(
            mock.clone(),
            *w.machine_sk.clone().expect("machine key"),
            guardian.pubkey(),
            vec!["wss://relay.example".into()],
        )
        .unwrap();
        w.inject_relay(std::sync::Arc::new(relay));
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let lock = Mutex::new(Some(w));

        // Within the window: STATUS carries the echo.
        let r = poll_once_locked(&lock, t0 + 5);
        assert!(r.status_emitted, "reason: {}", r.reason);
        let open = |ev: &NostrEvent| {
            nip59::unwrap_with_author(ev, &guardian_sk(), t0 + 5, nip59::MAX_JITTER_SECS).ok()
        };
        let statuses: Vec<String> = futures_events(&mock)
            .iter()
            .filter_map(open)
            .filter(|(r, a)| {
                r.kind == charter_primitives::kinds::CHARTER_DEVICE_STATUS && *a == machine
            })
            .map(|(r, _)| r.content)
            .collect();
        assert!(statuses
            .last()
            .unwrap()
            .contains("\"pairToken\":\"t0k3n42\""));

        // Past the window (heartbeat refresh forces a re-emit): echo is gone.
        let later = t0 + PAIR_TOKEN_WINDOW_SECS + 61;
        let r2 = poll_once_locked(&lock, later);
        assert!(r2.status_emitted);
        let open2 = |ev: &NostrEvent| {
            nip59::unwrap_with_author(ev, &guardian_sk(), later, nip59::MAX_JITTER_SECS).ok()
        };
        let statuses2: Vec<String> = futures_events(&mock)
            .iter()
            .filter_map(open2)
            .filter(|(r, a)| {
                r.kind == charter_primitives::kinds::CHARTER_DEVICE_STATUS && *a == machine
            })
            .map(|(r, _)| r.content)
            .collect();
        assert!(
            !statuses2.last().unwrap().contains("pairToken"),
            "expired token must not ride: {}",
            statuses2.last().unwrap()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole ask-for-more-time loop, headless over one in-memory relay:
    /// guardian signs clauses (open schedule + 1-min budget) → phone burns the
    /// budget and LOCKS → phone submits a time.extend ask through the spine
    /// broker (M16 pending-before-publish) → guardian opens the REQUEST wrap,
    /// signs a 30-min allow GRANT echoing reqId/nonce → phone polls, verifies
    /// (consume-before-enact), enacts into the inbox → the next tick drains it
    /// into the enforcing ledger and UNLOCKS. Re-delivered grant is a no-op.
    #[test]
    fn ask_for_more_time_full_loop_unlocks() {
        use charter_primitives::kinds::{CHARTER_DEVICE_REQUEST, GIFT_WRAP};
        use charter_proto::OpType;
        use charter_spine::lifecycle::RequestState;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};
        use charter_verify::test_support::GrantBuilder;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        // The broker reads the REAL clock (AndroidClock), so the whole test
        // runs on wall time — the all-day-open schedule keeps it deterministic
        // at any hour, and the wrap-jitter/freshness windows stay satisfied.
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let wrap_to_machine = |ev: &NostrEvent, seed: u8, at: u64| {
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        };

        // Guardian signs an all-day-open schedule + a 1-minute budget.
        let sched = ClauseBuilder::schedule(t0 - 500)
            .body(json!({
                "v": 1, "tz": "Europe/London",
                "weekly": {
                    "mon": [{"start": "00:00", "end": "23:59"}],
                    "tue": [{"start": "00:00", "end": "23:59"}],
                    "wed": [{"start": "00:00", "end": "23:59"}],
                    "thu": [{"start": "00:00", "end": "23:59"}],
                    "fri": [{"start": "00:00", "end": "23:59"}],
                    "sat": [{"start": "00:00", "end": "23:59"}],
                    "sun": [{"start": "00:00", "end": "23:59"}]
                },
                "issuedAt": t0 - 500
            }))
            .build(&guardian);
        let budget = ClauseBuilder::budget(t0 - 499)
            .body(json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 1, "issuedAt": t0 - 499
            }))
            .build(&guardian);
        mock.inject(wrap_to_machine(&sched, 20, t0));
        mock.inject(wrap_to_machine(&budget, 30, t0));

        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0);
        assert!(r.polled, "reason: {}", r.reason);

        // Burn the 1-minute budget: init tick, then a 300s active interval.
        let subj = machine.to_hex();
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            w.tick(Some(&subj), true, t0 as i64, None);
            let d = w.tick(Some(&subj), true, t0 as i64 + 300, None);
            assert!(locked(&d), "budget must be exhausted");

            // The child asks for more time (the lock-screen one-shot).
            let req_id = w
                .submit_request(
                    "time.extend",
                    "{\"minutesRequested\":30,\"reason\":\"\",\"limitHit\":\"budget\"}",
                )
                .expect("submit");
            let recs = w.list_requests(10);
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0].req_id.to_hex(), req_id);
            assert_eq!(recs[0].state, RequestState::Pending);
        }

        // Guardian side: open the REQUEST wrap, echo reqId/nonce in an allow.
        // Grant freshness is checked against the broker's REAL clock (±300s),
        // so the grant is stamped with fresh wall time.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let req_wraps: Vec<NostrEvent> = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            use charter_sys::relay::{Filter, RelayTransport};
            rt.block_on(mock.query(
                &["wss://relay.example".to_string()],
                Filter {
                    kinds: vec![GIFT_WRAP],
                    p_tags: vec![guardian.pubkey()],
                    ..Default::default()
                },
            ))
            .unwrap()
        };
        let request = req_wraps
            .iter()
            .filter_map(|wrp| {
                nip59::unwrap_with_author(wrp, &guardian_sk(), now, nip59::MAX_JITTER_SECS).ok()
            })
            .find(|(r, _)| r.kind == CHARTER_DEVICE_REQUEST)
            .map(|(r, _)| charter_proto::RequestPayload::from_json(&r.content).unwrap())
            .expect("guardian sees the ask");
        assert_eq!(request.op, OpType::TimeExtend);

        let mut gb = GrantBuilder::install_allow(request.req_id, request.nonce)
            .op(OpType::TimeExtend)
            .params(json!({"minutesGranted": 30, "limitHit": "budget"}))
            .ts(now)
            .exp(now + 240);
        gb.created_at = now;
        let grant = gb.build(&guardian);
        mock.inject(wrap_to_machine(&grant, 40, now));

        // Phone polls: verify → enact → inbox; the next tick unlocks.
        let r2 = poll_once_locked(&lock, now);
        assert!(r2.polled);
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let recs = w.list_requests(10);
            let d = w.tick(Some(&subj), true, t0 as i64 + 310, None);
            assert!(
                !locked(&d),
                "the granted extension must unlock; record={:?} decision={:?}",
                recs.first(),
                d.first().map(|x| (&x.reason, x.remaining_secs))
            );
            assert_eq!(recs[0].state, RequestState::Enacted, "{:?}", recs[0]);
        }

        // A re-delivered grant must not double-extend or flip state (M8/I3).
        let r3 = poll_once_locked(&lock, now + 10);
        assert!(r3.polled);
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            assert_eq!(w.list_requests(10)[0].state, RequestState::Enacted);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The DENY loop, headless — the case decented hit on 2026-07-26. The child
    /// asks; the guardian says no; the phone must (a) reach RequestState::Denied
    /// and (b) raise the Denied effect EXACTLY ONCE, so the ward is told the
    /// answer wherever they are without being nagged every tick.
    #[test]
    fn a_denied_ask_announces_itself_once() {
        use charter_primitives::kinds::{CHARTER_DEVICE_REQUEST, GIFT_WRAP};
        use charter_proto::OpType;
        use charter_spine::lifecycle::RequestState;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};
        use charter_verify::test_support::GrantBuilder;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let wrap_to_machine = |ev: &NostrEvent, seed: u8, at: u64| {
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        };

        let sched = ClauseBuilder::schedule(t0 - 500)
            .body(json!({
                "v": 1, "tz": "Europe/London",
                "weekly": {
                    "mon": [{"start": "00:00", "end": "23:59"}],
                    "tue": [{"start": "00:00", "end": "23:59"}],
                    "wed": [{"start": "00:00", "end": "23:59"}],
                    "thu": [{"start": "00:00", "end": "23:59"}],
                    "fri": [{"start": "00:00", "end": "23:59"}],
                    "sat": [{"start": "00:00", "end": "23:59"}],
                    "sun": [{"start": "00:00", "end": "23:59"}]
                },
                "issuedAt": t0 - 500
            }))
            .build(&guardian);
        let budget = ClauseBuilder::budget(t0 - 499)
            .body(json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 1, "issuedAt": t0 - 499
            }))
            .build(&guardian);
        mock.inject(wrap_to_machine(&sched, 20, t0));
        mock.inject(wrap_to_machine(&budget, 30, t0));

        let lock = Mutex::new(Some(w));
        assert!(poll_once_locked(&lock, t0).polled);

        let subj = machine.to_hex();
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            w.tick(Some(&subj), true, t0 as i64, None);
            let d = w.tick(Some(&subj), true, t0 as i64 + 300, None);
            assert!(locked(&d), "budget must be exhausted");
            // This tick also SEEDS the announced set (nothing denied yet), so
            // the assertion below is about a genuinely fresh refusal.
            w.submit_request(
                "time.extend",
                "{\"minutesRequested\":30,\"reason\":\"\",\"limitHit\":\"budget\"}",
            )
            .expect("submit");
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let req_wraps: Vec<NostrEvent> = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            use charter_sys::relay::{Filter, RelayTransport};
            rt.block_on(mock.query(
                &["wss://relay.example".to_string()],
                Filter {
                    kinds: vec![GIFT_WRAP],
                    p_tags: vec![guardian.pubkey()],
                    ..Default::default()
                },
            ))
            .unwrap()
        };
        let request = req_wraps
            .iter()
            .filter_map(|wrp| {
                nip59::unwrap_with_author(wrp, &guardian_sk(), now, nip59::MAX_JITTER_SECS).ok()
            })
            .find(|(r, _)| r.kind == CHARTER_DEVICE_REQUEST)
            .map(|(r, _)| charter_proto::RequestPayload::from_json(&r.content).unwrap())
            .expect("guardian sees the ask");

        // The guardian says no: a signed GRANT carrying decision=deny, 0 minutes.
        let mut gb = GrantBuilder::install_allow(request.req_id, request.nonce)
            .op(OpType::TimeExtend)
            .deny()
            .params(json!({"minutesGranted": 0, "limitHit": "budget"}))
            .ts(now)
            .exp(now + 240);
        gb.created_at = now;
        mock.inject(wrap_to_machine(&gb.build(&guardian), 40, now));

        assert!(poll_once_locked(&lock, now).polled);
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            assert_eq!(
                w.list_requests(10)[0].state,
                RequestState::Denied,
                "a signed deny must reach the record"
            );

            let d = w.tick(Some(&subj), true, t0 as i64 + 310, None);
            assert!(
                d.iter()
                    .any(|c| c.effects.iter().any(|e| matches!(e, dto::Effect::Denied))),
                "the ward must be told the answer"
            );
            assert!(locked(&d), "a deny never adds time");

            // ...and never again: a refusal announced every 2 seconds is nagging.
            for i in 311..316 {
                let again = w.tick(Some(&subj), true, t0 as i64 + i, None);
                assert!(
                    !again
                        .iter()
                        .any(|c| c.effects.iter().any(|e| matches!(e, dto::Effect::Denied))),
                    "the denial must be announced exactly once"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole install.apk loop, headless: the child asks to install a
    /// package; the guardian opens the ask and signs an allow that pins the
    /// exact signing-cert; the phone verifies → enacts → PARKS a durable
    /// install directive that Kotlin will drain; reporting `ok` clears it; and
    /// a re-delivered grant never double-queues (I1/M8 through to §2.4).
    #[test]
    fn install_apk_full_loop_queues_then_clears() {
        use charter_primitives::kinds::{CHARTER_DEVICE_REQUEST, GIFT_WRAP};
        use charter_proto::OpType;
        use charter_spine::lifecycle::RequestState;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};
        use charter_verify::test_support::GrantBuilder;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let wrap_to_machine = |ev: &NostrEvent, seed: u8, at: u64| {
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        };

        // Child side: ask to install Fenix (parent-staged). The install queue
        // is empty until a guardian-signed allow lands.
        let pkg = "org.mozilla.fenix";
        let cert = "ab".repeat(32); // the SHA-256 the parent pins.
        let lock = Mutex::new(Some(w));
        let req_id = {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let id = w
                .submit_request(
                    "install.apk",
                    &format!("{{\"packageName\":\"{pkg}\",\"source\":\"staged\"}}"),
                )
                .expect("submit install ask");
            assert!(w.drain_installs(t0).is_empty(), "nothing queued pre-grant");
            id
        };
        let r = poll_once_locked(&lock, t0);
        assert!(r.polled, "reason: {}", r.reason);

        // Guardian side: open the REQUEST wrap, echo reqId/nonce in an allow
        // that pins the package + cert (fresh wall-time for the ±300s window).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let req_wraps: Vec<NostrEvent> = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            use charter_sys::relay::{Filter, RelayTransport};
            rt.block_on(mock.query(
                &["wss://relay.example".to_string()],
                Filter {
                    kinds: vec![GIFT_WRAP],
                    p_tags: vec![guardian.pubkey()],
                    ..Default::default()
                },
            ))
            .unwrap()
        };
        let request = req_wraps
            .iter()
            .filter_map(|wrp| {
                nip59::unwrap_with_author(wrp, &guardian_sk(), now, nip59::MAX_JITTER_SECS).ok()
            })
            .find(|(r, _)| r.kind == CHARTER_DEVICE_REQUEST)
            .map(|(r, _)| charter_proto::RequestPayload::from_json(&r.content).unwrap())
            .expect("guardian sees the ask");
        assert_eq!(request.op, OpType::InstallApk);
        assert_eq!(request.req_id.to_hex(), req_id);

        let mut gb = GrantBuilder::install_allow(request.req_id, request.nonce)
            .op(OpType::InstallApk)
            .params(json!({
                "packageName": pkg,
                "versionCode": 424242,
                "signerCertSha256": cert,
                "source": "staged"
            }))
            .ts(now)
            .exp(now + 240);
        gb.created_at = now;
        let grant = gb.build(&guardian);
        mock.inject(wrap_to_machine(&grant, 40, now));

        // Phone polls: verify → enact → the directive is PARKED for Kotlin.
        let r2 = poll_once_locked(&lock, now);
        assert!(r2.polled);
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let queued = w.drain_installs(now);
            assert_eq!(queued.len(), 1, "the approved install must be parked");
            assert_eq!(queued[0].req_id, req_id);
            assert_eq!(queued[0].package_name, pkg);
            assert_eq!(queued[0].version_code, Some(424242));
            assert_eq!(queued[0].signer_cert_sha256, cert);
            assert_eq!(queued[0].source, "staged");
            assert_eq!(
                w.list_requests(10)[0].state,
                RequestState::Enacted,
                "the ask is Enacted once queued"
            );
        }

        // A re-delivered grant must NOT double-queue (M8/I3 idempotence).
        let r3 = poll_once_locked(&lock, now + 10);
        assert!(r3.polled);
        {
            let g = lock.lock().unwrap();
            let w = g.as_ref().unwrap();
            assert_eq!(w.drain_installs(now).len(), 1, "still exactly one");
        }

        // Kotlin reports success → the directive clears; a transient failure
        // would have left it for the next tick.
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            w.install_result(&req_id, "transient", "test");
            assert_eq!(w.drain_installs(now).len(), 1, "transient keeps it queued");
            w.install_result(&req_id, "ok", "");
            assert!(w.drain_installs(now).is_empty(), "ok clears the directive");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// C1 (review round 1, 2026-08-03): proves the ANDROID broker wiring
    /// itself — `Warden::build_broker`'s `EnactorRegistry`, not just the
    /// shared `charter-spine` machinery `linux/crates/charterd`'s
    /// `app_open_loop.rs` already proves — actually registers
    /// `AppOpenEnactor`. Before the fix, `app.open` had no grant params at
    /// all, so an allow could never verify; a registry that simply forgot to
    /// register the (now-required) enactor would strand every allow at
    /// `Enacting` -> `Failed` instead, which is exactly the config-only
    /// mistake this test — as opposed to the shared-crate one — would catch.
    #[test]
    fn app_open_full_loop_reaches_enacted() {
        use charter_primitives::kinds::{CHARTER_DEVICE_REQUEST, GIFT_WRAP};
        use charter_proto::OpType;
        use charter_spine::lifecycle::RequestState;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};
        use charter_verify::test_support::GrantBuilder;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let wrap_to_machine = |ev: &NostrEvent, seed: u8, at: u64| {
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        };

        let pkg = "com.mojang.minecraftpe";
        let lock = Mutex::new(Some(w));
        let req_id = {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            w.submit_request("app.open", &format!("{{\"pkg\":\"{pkg}\"}}"))
                .expect("submit app.open ask")
        };
        let r = poll_once_locked(&lock, t0);
        assert!(r.polled, "reason: {}", r.reason);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let req_wraps: Vec<NostrEvent> = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            use charter_sys::relay::{Filter, RelayTransport};
            rt.block_on(mock.query(
                &["wss://relay.example".to_string()],
                Filter {
                    kinds: vec![GIFT_WRAP],
                    p_tags: vec![guardian.pubkey()],
                    ..Default::default()
                },
            ))
            .unwrap()
        };
        let request = req_wraps
            .iter()
            .filter_map(|wrp| {
                nip59::unwrap_with_author(wrp, &guardian_sk(), now, nip59::MAX_JITTER_SECS).ok()
            })
            .find(|(r, _)| r.kind == CHARTER_DEVICE_REQUEST)
            .map(|(r, _)| charter_proto::RequestPayload::from_json(&r.content).unwrap())
            .expect("guardian sees the ask");
        assert_eq!(request.op, OpType::AppOpen);
        assert_eq!(request.req_id.to_hex(), req_id);

        // The answer-signal grant — {pkg, minutesGranted} — echoes pkg
        // verbatim; the AppHold clause that actually opens the app is a
        // separate, guardian-side apps clause, out of scope for this loop.
        let mut gb = GrantBuilder::install_allow(request.req_id, request.nonce)
            .op(OpType::AppOpen)
            .params(json!({"pkg": pkg, "minutesGranted": 30}))
            .ts(now)
            .exp(now + 240);
        gb.created_at = now;
        let grant = gb.build(&guardian);
        mock.inject(wrap_to_machine(&grant, 40, now));

        let r2 = poll_once_locked(&lock, now);
        assert!(r2.polled);
        {
            let g = lock.lock().unwrap();
            let w = g.as_ref().unwrap();
            // Before the fix this stayed Pending forever (an allow could
            // never verify) — the whole point of this test.
            assert_eq!(
                w.list_requests(10)[0].state,
                RequestState::Enacted,
                "{:?}",
                w.list_requests(10)[0]
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Offline resilience (§2.2): with EVERY relay refusing, the STATUS wrap
    /// and a child's ask both PARK in the outbox instead of vanishing; when
    /// the network returns (fresh relay, same disk — a restart, even), the
    /// drain delivers both and the guardian can open the parked ask.
    #[test]
    fn offline_spool_parks_and_drains_after_network_returns() {
        use charter_primitives::kinds::{CHARTER_DEVICE_REQUEST, GIFT_WRAP};
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59;

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();

        // The network is down: every publish to the pinned relay fails.
        let dead = MockRelayTransport::new().with_failing_relay("wss://relay.example");
        w.wire_test_relay(dead).unwrap();
        let lock = Mutex::new(Some(w));

        let r = poll_once_locked(&lock, t0);
        assert!(r.polled);
        assert!(!r.status_emitted, "nothing can be emitted offline");
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            // The child asks while offline — M16 keeps it Pending, the spool
            // keeps the wrap.
            w.submit_request(
                "time.extend",
                "{\"minutesRequested\":30,\"reason\":\"\",\"limitHit\":\"budget\"}",
            )
            .expect("submit persists + spools even offline");
            let spooled = crate::outbox::Outbox::new(&w.base).len();
            assert_eq!(spooled, 2, "one STATUS (latest-only) + one REQUEST parked");
        }

        // The network returns (fresh relay, same disk) — the drain delivers.
        let alive = MockRelayTransport::new();
        {
            let mut g = lock.lock().unwrap();
            g.as_mut().unwrap().wire_test_relay(alive.clone()).unwrap();
        }
        let r2 = poll_once_locked(&lock, t0 + 30);
        assert!(r2.polled);
        assert!(
            r2.reason.contains("spool: 2 retried"),
            "reason: {}",
            r2.reason
        );
        {
            let g = lock.lock().unwrap();
            assert_eq!(
                crate::outbox::Outbox::new(&g.as_ref().unwrap().base).len(),
                0,
                "outbox drained"
            );
        }

        // The guardian can open the parked ask off the relay.
        let wraps = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            use charter_sys::relay::{Filter, RelayTransport};
            rt.block_on(alive.query(
                &["wss://relay.example".to_string()],
                Filter {
                    kinds: vec![GIFT_WRAP],
                    p_tags: vec![guardian.pubkey()],
                    ..Default::default()
                },
            ))
            .unwrap()
        };
        let ask = wraps
            .iter()
            .filter_map(|wr| {
                nip59::unwrap_with_author(wr, &guardian_sk(), t0 + 30, nip59::MAX_JITTER_SECS).ok()
            })
            .find(|(r, a)| r.kind == CHARTER_DEVICE_REQUEST && *a == machine);
        assert!(ask.is_some(), "the offline ask reached the guardian");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The parent-gated unpair, headless: a paired+enforcing device honors a
    /// guardian-signed RELEASE — goes inert (unlocked, not-configured) — but
    /// IGNORES a release from anyone else (the child can't forge it), and after
    /// release can re-pair to a DIFFERENT guardian.
    #[test]
    fn guardian_release_unpairs_but_a_forged_one_does_not() {
        use charter_primitives::kinds::CHARTER_DEVICE_RELEASE;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 100).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();

        // Enforce a paused schedule → locked + configured.
        let sched = ClauseBuilder::schedule(t0 - 50)
            .body(json!({"v":1,"tz":"Europe/London","paused":true,"weekly":{},"issuedAt": t0 - 50}))
            .build(&guardian);
        assert!(
            w.ingest_clause(&serde_json::to_string(&sched).unwrap(), t0)
                .accepted
        );
        let subj = w.pairing_state().subject.unwrap();
        assert!(locked(&w.tick(Some(&subj), true, t0 as i64, None)));

        // A signed RELEASE — but from an ATTACKER, not the guardian.
        let release_wrap = |signer: &charter_sys::signer::SeedSigner, seed: u8| {
            let payload = charter_proto::ReleasePayload {
                v: 1,
                machine,
                issued_at: t0,
            };
            let ev = charter_verify::test_support::sign_event(
                signer,
                CHARTER_DEVICE_RELEASE,
                t0,
                vec![charter_primitives::kinds::marker_tag()],
                payload.to_json(),
            );
            nip59::wrap(
                &Rumor::from_signed_event(&ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed ^ 0x11; 32],
                    wrap_nonce: [seed ^ 0x22; 32],
                    seal_created_at: t0,
                    wrap_created_at: t0,
                },
            )
            .expect("wrap")
        };

        // The attacker's release is on the relay — it must be IGNORED.
        let attacker = charter_sys::signer::SeedSigner::from_seed(0x99);
        let mock = MockRelayTransport::new();
        mock.inject(release_wrap(&attacker, 40));
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0 + 1);
        assert!(
            !r.released,
            "a forged release must NOT unpair (parent-gated)"
        );
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            assert!(
                w.pairing_state().paired,
                "still paired after a forged release"
            );
            assert!(locked(&w.tick(Some(&subj), true, t0 as i64 + 1, None)));
        }

        // Now the REAL guardian releases it.
        mock.inject(release_wrap(&guardian.signer, 60));
        let r2 = poll_once_locked(&lock, t0 + 2);
        assert!(
            r2.released,
            "the guardian's release must unpair; {}",
            r2.reason
        );
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let st = w.pairing_state();
            assert!(!st.paired, "unpaired after the guardian release");
            assert!(st.relays.is_empty());
            // The tick now emits an inert + UNLOCKED decision so Kotlin lifts
            // every restriction.
            let d = w.tick(Some(&subj), true, t0 as i64 + 2, None);
            assert!(!locked(&d));
            assert!(!configured(&d), "no charter after release");
        }

        // Survives a restart AND can re-pair to a DIFFERENT guardian (pin-once
        // cleared): the old clauses are gone, so the new pairing starts clean.
        drop(lock);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert!(
            !w2.pairing_state().paired,
            "release persisted across restart"
        );
        let other = TestGuardian::from_seed(0x33);
        let uri2 = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            other.pubkey().to_hex()
        );
        assert!(
            w2.pair(&uri2, t0 + 3).is_ok(),
            "re-pair to a new guardian works"
        );
        assert_eq!(
            w2.pairing_state().guardian.as_deref(),
            Some(other.pubkey().to_hex().as_str())
        );
        // No resurrected clauses from the old guardian.
        let subj2 = w2.pairing_state().subject.unwrap();
        assert!(!configured(&w2.tick(
            Some(&subj2),
            true,
            t0 as i64 + 4,
            None
        )));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A release, once applied, keeps living on the relay — the poll
    /// lookback (`nip59::poll_since`) and the release's own 48h freshness
    /// window mean it authenticates cleanly for up to two days. If the
    /// guardian re-pairs the SAME device to the SAME guardian within that
    /// window (exactly "disconnect, then set up again" — caught live
    /// 2026-07-22), the stale release must NOT re-unpair it: it predates the
    /// new pairing's `paired_at`, so it's superseded, not a fresh instruction.
    /// A genuinely NEW release (issued after the re-pairing) must still work.
    #[test]
    fn redelivered_release_from_before_a_repair_does_not_reunpair() {
        use charter_primitives::kinds::CHARTER_DEVICE_RELEASE;
        use charter_sys::relay::MockRelayTransport;
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 100).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();

        let release_wrap = |issued_at: u64, seed: u8| {
            let payload = charter_proto::ReleasePayload {
                v: 1,
                machine,
                issued_at,
            };
            let ev = charter_verify::test_support::sign_event(
                &guardian.signer,
                CHARTER_DEVICE_RELEASE,
                issued_at,
                vec![charter_primitives::kinds::marker_tag()],
                payload.to_json(),
            );
            nip59::wrap(
                &Rumor::from_signed_event(&ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed ^ 0x11; 32],
                    wrap_nonce: [seed ^ 0x22; 32],
                    seal_created_at: issued_at,
                    wrap_created_at: issued_at,
                },
            )
            .expect("wrap")
        };

        // The guardian releases at t0 — applies, as proven by the sibling test.
        let mock = MockRelayTransport::new();
        mock.inject(release_wrap(t0, 10));
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0 + 1);
        assert!(r.released, "the release must apply; {}", r.reason);
        assert!(
            !lock
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .pairing_state()
                .paired
        );

        // Re-pair to the SAME guardian shortly after, at t0+10.
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            let uri2 = format!(
                "bunker://{}?relay=wss://relay.example&kind=charter",
                guardian.pubkey().to_hex()
            );
            w.pair(&uri2, t0 + 10).unwrap();
            assert!(w.pairing_state().paired, "re-paired to the same guardian");
            // pair()'s rebuild_relay() clobbers the injected mock — rewire it.
            w.wire_test_relay(mock.clone()).unwrap();
        }

        // The relay still has the OLD (t0) release — a durable relay would
        // return it again inside the 48h lookback. Redeliver it.
        mock.inject(release_wrap(t0, 20));
        let r2 = poll_once_locked(&lock, t0 + 11);
        assert!(
            !r2.released,
            "a release predating the current pairing must be ignored"
        );
        assert!(
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .pairing_state()
                .paired,
            "still paired — the stale release did not re-unpair the device"
        );

        // A GENUINELY NEW release, issued AFTER the re-pairing, still works.
        mock.inject(release_wrap(t0 + 20, 30));
        let r3 = poll_once_locked(&lock, t0 + 21);
        assert!(
            r3.released,
            "a release issued after the re-pairing must still apply; {}",
            r3.reason
        );
        assert!(
            !lock
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .pairing_state()
                .paired
        );

        drop(lock);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Sub-minute usage must not render on the ward-facing lock screen
    /// ("0s used today" — issue #41); at a minute and beyond it appears in
    /// minutes, matching the spine's lock_info wording.
    #[test]
    fn used_line_omits_sub_minute_usage() {
        use charter_transport::nip59::{self, Rumor, WrapRandomness};

        let base = temp_base(concat!(module_path!(), line!()));
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        let t0 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        let mock = charter_sys::relay::MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();

        let wrap_to_machine = |ev: &NostrEvent, seed: u8, at: u64| {
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        };

        // A 90-minute daily budget (no schedule — the budget alone drives
        // used_line; nothing locks inside this test's two minutes).
        let budget = ClauseBuilder::budget(t0 - 499)
            .body(json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 90, "issuedAt": t0 - 499
            }))
            .build(&guardian);
        mock.inject(wrap_to_machine(&budget, 40, t0));

        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, t0);
        assert!(r.polled, "reason: {}", r.reason);

        let mut g = lock.lock().unwrap();
        let w = g.as_mut().unwrap();
        let subj = machine.to_hex();

        // 30 seconds of active use: cap renders, raw seconds do not.
        w.tick(Some(&subj), true, t0 as i64, None);
        w.tick(Some(&subj), true, t0 as i64 + 30, None);
        let li = w.lock_info(t0 as i64 + 30);
        assert_eq!(li.used_line, "up to 1h 30m a day");

        // Past one minute: the suffix appears, in minutes.
        w.tick(Some(&subj), true, t0 as i64 + 90, None);
        let li = w.lock_info(t0 as i64 + 90);
        assert_eq!(li.used_line, "up to 1h 30m a day — 1m used today");

        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Drain the mock relay's stored events (query with a match-all filter).
    fn futures_events(mock: &charter_sys::relay::MockRelayTransport) -> Vec<NostrEvent> {
        use charter_sys::relay::{Filter, RelayTransport};
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(mock.query(
            &["wss://relay.example".to_string()],
            Filter {
                kinds: vec![charter_primitives::kinds::GIFT_WRAP],
                ..Default::default()
            },
        ))
        .unwrap()
    }
}

#[cfg(test)]
mod update_health_tests {

    /// A directive that keeps failing must become VISIBLE. Robin's phone retried
    /// a broken staging path every 17 seconds for two days while MyCharter
    /// showed nothing but an Update button that kept reappearing — identical,
    /// from the guardian's chair, to "still downloading".
    #[test]
    fn repeated_failures_accumulate_and_surface() {
        let base = std::env::temp_dir().join(format!("charter-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let q = crate::install::InstallQueue::new(&base);
        let item = crate::install::PendingInstall {
            req_id: "aa".into(),
            package_name: "org.forgesworn.charter".into(),
            version_code: Some(16),
            signer_cert_sha256: "ab".repeat(32),
            source: "url".into(),
            url: Some("https://example/x.apk".into()),
            apk_sha256: Some("cd".repeat(32)),
            at: 1_000,
            attempts: 0,
            last_error: None,
            terminal: false,
            retry_at: None,
        };
        q.put(&item);

        // Three failed rounds, as the device would report them.
        for _ in 0..3 {
            let mut cur = q.get("aa").expect("still queued");
            cur.attempts = cur.attempts.saturating_add(1);
            cur.last_error = Some("couldn't download the update".into());
            // `put` would be a NO-OP here (it dedupes on reqId and refuses to
            // touch an existing entry) — which silently threw the retry count
            // away until this test caught it.
            q.update(&cur);
        }

        // And `put` must still refuse to resurrect/alter an existing entry.
        let mut sneaky = q.get("aa").expect("queued");
        sneaky.attempts = 999;
        q.put(&sneaky);
        assert_eq!(q.get("aa").unwrap().attempts, 3, "put must not overwrite");

        let got = q.get("aa").expect("a failing directive stays queued");
        assert_eq!(got.attempts, 3, "each failure must be counted");
        assert_eq!(
            got.last_error.as_deref(),
            Some("couldn't download the update")
        );

        // Reading one item must never sweep the queue (the bug that ate it).
        assert!(q.get("aa").is_some());
        assert_eq!(q.list(1_000).len(), 1);

        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod maintenance_span_tests {
    use super::*;

    /// A real warden on a temp base dir, with a ward but no relay.
    fn warden(tag: &str) -> (Warden, String) {
        let base =
            std::env::temp_dir().join(format!("charter-span-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x11; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        (w, hex)
    }

    /// Write the maintenance clause directly — this exercises the SPAN, not
    /// clause verification, which has its own tests.
    fn open_window(w: &Warden, subject_hex: &str, issued_at: u64, until: u64) {
        let body = serde_json::json!({ "v": 1, "untilUnix": until, "issuedAt": issued_at });
        w.child_clauses
            .put_child_clause(
                subject_hex,
                charter_proto::ClauseKind::Maintenance.store_key(),
                issued_at,
                &body.to_string(),
            )
            .expect("stored");
    }

    fn span_of(json: &str) -> (u64, Option<u64>, bool) {
        let v: serde_json::Value = serde_json::from_str(json).expect("json");
        (
            v["startedAt"].as_u64().unwrap_or(0),
            v["endedAt"].as_u64(),
            v["open"].as_bool().unwrap_or(false),
        )
    }

    #[test]
    fn nothing_is_reported_before_any_window_has_opened() {
        let (mut w, _hex) = warden("none");
        assert_eq!(w.maintenance_span(1_000), "{}");
    }

    #[test]
    fn the_span_starts_when_the_device_sees_the_window_and_ends_when_it_shuts() {
        let (mut w, hex) = warden("basic");
        open_window(&w, &hex, 1_000, 2_800);

        // First sight at 1_000 — not the clause's issuedAt, but when we looked.
        let (started, ended, open) = span_of(&w.maintenance_span(1_000));
        assert_eq!(started, 1_000);
        assert_eq!(ended, None);
        assert!(open);

        // Still open later: the start must NOT drift forward, or the account
        // would silently stop covering the beginning of the window.
        let (started, _, open) = span_of(&w.maintenance_span(2_000));
        assert_eq!(started, 1_000, "the start is first sight, once");
        assert!(open);

        // Past the expiry: shut, and bounded by when we noticed.
        let (started, ended, open) = span_of(&w.maintenance_span(3_000));
        assert_eq!(started, 1_000);
        assert_eq!(ended, Some(3_000));
        assert!(!open);
    }

    /**
     * THE case this slot exists for. Closing early publishes a NEWER
     * maintenance clause whose `issuedAt` is the moment of closing — so the
     * open clause, and with it the real start, is gone from the store exactly
     * when the guardian most wants the account. The local record must survive
     * that and still cover the whole window.
     */
    #[test]
    fn an_early_close_cannot_erase_when_the_window_started() {
        let (mut w, hex) = warden("early-close");
        open_window(&w, &hex, 1_000, 2_800);
        let (started, _, open) = span_of(&w.maintenance_span(1_000));
        assert_eq!(started, 1_000);
        assert!(open);

        // The guardian presses Close at 1_500: a clause issued now, already shut.
        open_window(&w, &hex, 1_500, 1_500);

        let (started, ended, open) = span_of(&w.maintenance_span(1_500));
        assert!(!open, "closing early must shut the window");
        assert_eq!(started, 1_000, "the original start must survive the close");
        assert_eq!(
            ended,
            Some(1_500),
            "and the account ends where it was closed"
        );
    }

    #[test]
    fn a_closed_span_stays_reportable_until_the_next_window() {
        let (mut w, hex) = warden("reportable");
        open_window(&w, &hex, 1_000, 1_100);
        w.maintenance_span(1_000);
        let (started, ended, _) = span_of(&w.maintenance_span(2_000));
        assert_eq!((started, ended), (1_000, Some(2_000)));

        // Re-reading it much later must not move or reopen anything: the
        // guardian's account of the last window is a fixed fact.
        let (started, ended, open) = span_of(&w.maintenance_span(9_999));
        assert_eq!((started, ended), (1_000, Some(2_000)));
        assert!(!open);
    }

    /// The ward's notice takes its minutes from THIS number. It was taking them
    /// from the core's one-hour cap instead, so a 30-minute window told the
    /// child they had 60 (Robin's phone, 2026-07-30). A ward must never be
    /// told they have longer than they really do.
    #[test]
    fn an_open_span_reports_the_windows_real_expiry_not_the_cap() {
        let (mut w, hex) = warden("until");
        open_window(&w, &hex, 1_000, 1_000 + 30 * 60);

        let v: serde_json::Value = serde_json::from_str(&w.maintenance_span(1_000)).expect("json");
        assert_eq!(
            v["untilUnix"].as_u64(),
            Some(1_000 + 30 * 60),
            "a 30-minute window must report 30 minutes, not the 1-hour ceiling"
        );

        // Shut: there is no notice to number, so no expiry is claimed.
        let v: serde_json::Value = serde_json::from_str(&w.maintenance_span(9_999)).expect("json");
        assert!(
            v["untilUnix"].is_null(),
            "a shut window claims no time left"
        );
    }

    #[test]
    fn a_second_window_starts_a_fresh_span_rather_than_extending_the_old_one() {
        let (mut w, hex) = warden("second");
        open_window(&w, &hex, 1_000, 1_100);
        w.maintenance_span(1_000);
        w.maintenance_span(2_000); // shut

        open_window(&w, &hex, 5_000, 6_800);
        let (started, ended, open) = span_of(&w.maintenance_span(5_000));
        assert_eq!(
            started, 5_000,
            "a new window must not inherit the old start"
        );
        assert_eq!(ended, None);
        assert!(open);
    }
}

#[cfg(test)]
mod persist_tests {
    use super::*;
    use charter_proto::ClauseKind;
    use serde_json::json;

    // Mon 2026-06-29 18:00 BST — inside the window the schedule below allows.
    const IN_WINDOW: i64 = 1_782_752_400;

    /// A real warden on a temp base dir, with a ward under a week schedule so
    /// the tick is not inert. Returns the ward's hex and the usage file.
    fn ruled_warden(tag: &str) -> (Warden, String, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("charter-persist-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x11; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        let body = json!({
            "v": 1,
            "tz": "Europe/London",
            "weekly": { "mon": [{ "start": "16:00", "end": "20:00" }] },
            "issuedAt": 1
        });
        w.child_clauses
            .put_child_clause(&hex, ClauseKind::Schedule.store_key(), 1, &body.to_string())
            .expect("stored");
        let usage = base.join("usage.json");
        (w, hex, usage)
    }

    /// The battery fix, stated as a property: the loop runs a few times a
    /// second, and a phone that is asleep, locked or simply not being used
    /// credits nothing — so those ticks must not touch the disk at all.
    ///
    /// Asserted by planting a sentinel where the snapshot lives: if the tick
    /// rewrote the file the sentinel is gone. Deliberately not an mtime check,
    /// which two writes in the same millisecond would pass.
    #[test]
    fn an_idle_tick_does_not_rewrite_the_ledger() {
        let (mut w, _hex, usage) = ruled_warden("idle");

        // First tick establishes the file.
        w.tick(None, false, IN_WINDOW, None);
        assert!(usage.exists(), "the first tick should write the ledger");

        std::fs::write(&usage, b"SENTINEL").expect("plant");
        // Dark screen, nothing in the foreground: no accrual, nothing to save.
        w.tick(None, false, IN_WINDOW + 2, None);
        w.tick(None, false, IN_WINDOW + 4, None);
        assert_eq!(
            std::fs::read_to_string(&usage).expect("read"),
            "SENTINEL",
            "an idle tick rewrote a ledger it had not changed",
        );
    }

    /// The other half, and the one that matters more: skipping writes must
    /// never lose time. The moment the ward is actually using the phone the
    /// snapshot changes, and it goes to disk on that very tick — never
    /// deferred, so a kill can't cost the ward's day or hand it back to them.
    #[test]
    fn a_tick_that_accrues_writes_immediately() {
        let (mut w, hex, usage) = ruled_warden("active");

        w.tick(None, false, IN_WINDOW, None);
        std::fs::write(&usage, b"SENTINEL").expect("plant");

        // Screen lit, the ward's own session in the foreground: time accrues.
        w.tick(Some(&hex), true, IN_WINDOW + 60, None);
        assert_ne!(
            std::fs::read_to_string(&usage).expect("read"),
            "SENTINEL",
            "accrued time was left in memory instead of being saved",
        );
    }
}

/// Named-times ("buckets") enforcement on Android — Task 8, the parity
/// headline of the named-times branch: buckets go from stored-but-never-read
/// to actually metered and enforced. Clause bodies are written directly to
/// the child-clause store (bypassing the signature-verification machinery
/// already covered by `mod tests`'s ingest-clause tests) — this module tests
/// the pure meter/suspend/gift-routing logic, mirroring charterd's own
/// `runtime.rs` bucket test suite field-for-field.
#[cfg(test)]
mod bucket_tests {
    use super::*;
    use charter_proto::ClauseKind;
    use serde_json::json;

    // Mon 2026-06-29 17:00 UTC — an ordinary weekday afternoon, far from any
    // day/week boundary so short test spans never straddle a rollover.
    const T0: i64 = 1_782_752_400;

    fn locked(decisions: &[dto::ChildDecision]) -> bool {
        decisions.first().map(|d| d.locked).unwrap_or(false)
    }

    fn play_bucket(daily: Option<u16>, weekly: Option<u16>) -> serde_json::Value {
        json!({
            "id": "play",
            "label": "Play",
            "apps": ["com.mojang.play"],
            "dailyMinutes": daily,
            "weeklyMinutes": weekly,
        })
    }

    fn buckets_body(buckets: Vec<serde_json::Value>, paused: bool) -> serde_json::Value {
        json!({
            "v": 1,
            "buckets": buckets,
            "paused": paused,
            "tz": "UTC",
            "issuedAt": 1,
        })
    }

    /// A real warden, paired to nobody, with a ward under a generous whole-
    /// device daily budget (600 minutes) so ordinary schedule/budget
    /// enforcement never interferes with the bucket assertions — the tick is
    /// never inert and the whole device never locks on its own. The buckets
    /// clause (if any) is planted directly; callers add/replace clauses via
    /// the returned handle + `hex`.
    fn bucket_warden(tag: &str, buckets: Option<serde_json::Value>) -> (Warden, String) {
        let base =
            std::env::temp_dir().join(format!("charter-buckets-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x33; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        let budget = json!({"v": 1, "tz": "UTC", "dailyMinutes": 600, "issuedAt": 1});
        w.child_clauses
            .put_child_clause(&hex, ClauseKind::Budget.store_key(), 1, &budget.to_string())
            .expect("stored budget");
        if let Some(b) = buckets {
            w.child_clauses
                .put_child_clause(&hex, ClauseKind::Buckets.store_key(), 1, &b.to_string())
                .expect("stored buckets");
        }
        (w, hex)
    }

    fn put_buckets(w: &Warden, hex: &str, body: &serde_json::Value) {
        w.child_clauses
            .put_child_clause(hex, ClauseKind::Buckets.store_key(), 2, &body.to_string())
            .expect("stored buckets");
    }

    fn put_gift(w: &Warden, hex: &str, id: &str, minutes: u16, group_id: Option<&str>) {
        let mut body = json!({
            "v": 1,
            "issuedAt": T0 as u64 - 60,
            "id": id,
            "minutes": minutes,
            "expiresAt": T0 as u64 + 6 * 3600,
        });
        if let Some(gid) = group_id {
            body["groupId"] = json!(gid);
        }
        w.child_clauses
            .put_child_clause(hex, ClauseKind::Gift.store_key(), 1, &body.to_string())
            .expect("stored gift");
    }

    fn view(w: &Warden, now: i64, id: &str) -> serde_json::Value {
        let payload: serde_json::Value = serde_json::from_str(&w.bucket_views_json(now)).unwrap();
        payload["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no bucket {id} in {payload}"))
    }

    /// A real warden with a ward under NO clause at all except `buckets` — no
    /// schedule, no budget. This is the ordinary shape of a family whose ONLY
    /// rule is a named-times bucket ("Play is an hour a day"): MyCharter signs
    /// only the dimensions that changed, so a buckets-only charter is routine,
    /// not an edge case.
    fn bucket_only_warden(tag: &str, buckets: serde_json::Value) -> (Warden, String) {
        let base = std::env::temp_dir().join(format!(
            "charter-buckets-only-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x44; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::Buckets.store_key(),
                1,
                &buckets.to_string(),
            )
            .expect("stored buckets");
        (w, hex)
    }

    /// The headline behaviour: a foreground app inside a named bucket credits
    /// BOTH axes of that bucket's meter — alongside, never instead of, the
    /// ordinary screen credit — while the whole device stays unlocked.
    #[test]
    fn a_bucketed_foreground_pkg_credits_the_meter_day_and_week() {
        let (mut w, hex) = bucket_warden(
            "credit",
            Some(buckets_body(vec![play_bucket(Some(60), Some(300))], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 300, Some("com.mojang.play"));
        assert!(!locked(&d), "spending a bucket must never lock the device");

        let play = view(&w, T0 + 300, "play");
        assert_eq!(play["usedSeconds"], 300, "day meter: {play}");
        assert_eq!(play["limitSeconds"], 3600);
        assert_eq!(play["remainingSeconds"], 3300, "day binds: {play}");
        assert_eq!(play["weekLimitSeconds"], 18000);
        assert_eq!(
            play["weekRemainingSeconds"], 17700,
            "week meter must credit alongside the day meter: {play}"
        );
        assert_eq!(play["spent"], false);
        assert_eq!(play["capped"], true);

        // "Bucket time also charges the day": an hour of Minecraft is an hour
        // of screen time AND an hour of Play, not one instead of the other —
        // the whole-device budget pool (600 minutes = 36000s here) must show
        // the SAME 300s drawn down too.
        assert_eq!(
            w.time_left(T0 + 300).budget_secs,
            36_000 - 300,
            "the ordinary screen/budget meter must also move"
        );
    }

    /// A group app still visible beside the foreground one (picture-in-picture,
    /// split screen) is charged too, once, however many of its apps show.
    #[test]
    fn a_visible_group_app_behind_the_foreground_is_charged() {
        let (mut w, hex) = bucket_warden(
            "visible",
            Some(buckets_body(vec![play_bucket(Some(60), Some(300))], false)),
        );
        w.set_visible_packages(r#"["com.mojang.play", "com.mojang.play"]"#);
        w.tick(Some(&hex), true, T0, Some("com.notes"));
        w.tick(Some(&hex), true, T0 + 300, Some("com.notes"));
        let play = view(&w, T0 + 300, "play");
        assert_eq!(play["usedSeconds"], 300, "charged while it shows: {play}");
        // Once it is gone, nothing more.
        w.set_visible_packages("[]");
        w.tick(Some(&hex), true, T0 + 600, Some("com.notes"));
        assert_eq!(view(&w, T0 + 600, "play")["usedSeconds"], 300);
    }

    /// Spending the DAY axis closes the bucket's own apps — and ONLY those
    /// apps, never the device.
    #[test]
    fn the_daily_cap_suspends_only_the_bucket_apps() {
        let (mut w, hex) = bucket_warden(
            "daily-cap",
            Some(buckets_body(vec![play_bucket(Some(1), None)], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 61, Some("com.mojang.play"));
        assert!(!locked(&d), "the DEVICE must stay unlocked");

        let suspended = w.bucket_suspensions(T0 + 61).unwrap();
        assert_eq!(suspended, vec!["com.mojang.play".to_string()]);

        let play = view(&w, T0 + 61, "play");
        assert_eq!(play["remainingSeconds"], 0);
        assert_eq!(play["spent"], true);
    }

    /// The weekly wall binds even with daily headroom left — the two axes
    /// are each independently binding, never summed.
    #[test]
    fn the_weekly_wall_closes_the_bucket_while_daily_headroom_remains() {
        let (mut w, hex) = bucket_warden(
            "weekly-cap",
            Some(buckets_body(vec![play_bucket(Some(60), Some(1))], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T0 + 61, Some("com.mojang.play"));

        let suspended = w.bucket_suspensions(T0 + 61).unwrap();
        assert_eq!(
            suspended,
            vec!["com.mojang.play".to_string()],
            "the weekly wall alone must close the bucket"
        );
        let play = view(&w, T0 + 61, "play");
        assert_eq!(play["usedSeconds"], 61, "the day axis has plenty left");
        assert_eq!(play["weekRemainingSeconds"], 0);
        assert_eq!(play["remainingSeconds"], 0, "the tighter axis binds");
    }

    /// A named-times gift re-opens BOTH walls today — the extension pool is
    /// one shared pot per bucket, not per-axis. M-4 (2026-08-03): the
    /// ward-facing `remainingSeconds` must count down HONESTLY through the
    /// granted surplus — cap PLUS extra, minus what's actually been spent —
    /// not clamp/freeze at the base cap the moment the gift lands (the old
    /// shape read a flat, unmoving 60s here forever, hardware-proven as
    /// "15m of 15m left" frozen through 18m24s of continued play).
    #[test]
    fn a_group_gift_reopens_both_walls_today() {
        let (mut w, hex) = bucket_warden(
            "group-gift",
            Some(buckets_body(vec![play_bucket(Some(1), None)], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T0 + 60, Some("com.mojang.play"));
        assert_eq!(
            w.bucket_suspensions(T0 + 60).unwrap(),
            vec!["com.mojang.play".to_string()],
            "spent before the gift"
        );

        put_gift(&w, &hex, "extra-play", 10, Some("play"));
        let d = w.tick(Some(&hex), true, T0 + 60, None);
        assert!(
            d[0].effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { minutes: 10 })),
            "the gift must ride as a Granted effect: {:?}",
            d[0].effects
        );
        assert!(
            w.bucket_suspensions(T0 + 60).unwrap().is_empty(),
            "a group gift must reopen the bucket the same tick"
        );
        let v1 = view(&w, T0 + 60, "play");
        assert_eq!(
            v1["limitSeconds"], 660,
            "the shown cap grows by the 600s gift: 60s base + 600s extra: {v1}"
        );
        assert_eq!(
            v1["remainingSeconds"], 600,
            "660s total - 60s already spent, honestly: {v1}"
        );
        assert_eq!(v1["spent"], false);

        // The ward keeps playing INTO the surplus: the clock must MOVE
        // between ticks, never sit pinned at v1's figure.
        let d2 = w.tick(Some(&hex), true, T0 + 120, Some("com.mojang.play"));
        assert!(
            !d2[0].locked,
            "the device must stay unlocked in the surplus"
        );
        assert!(
            w.bucket_suspensions(T0 + 120).unwrap().is_empty(),
            "the surplus must still be open"
        );
        let v2 = view(&w, T0 + 120, "play");
        assert_eq!(v2["usedSeconds"], 120, "raw spend keeps rising: {v2}");
        assert_eq!(v2["remainingSeconds"], 540, "660s - 120s spent: {v2}");
        assert!(
            // Unwrapped, not compared as `Option<i64>`: `None < Some(_)` is
            // `true` in `Option`'s own `Ord` impl, so if `remainingSeconds`
            // were ever renamed or dropped on one side this would keep
            // passing vacuously instead of failing loudly (found in review).
            v2["remainingSeconds"]
                .as_i64()
                .expect("remainingSeconds present")
                < v1["remainingSeconds"]
                    .as_i64()
                    .expect("remainingSeconds present"),
            "remaining must move between two ticks inside the surplus: {v1} -> {v2}"
        );

        // Only once the FULL 660s (cap+extra) is spent does the bucket close
        // again — not the moment the base 60s cap alone was reached. Ticked
        // in <=100s steps (a real device ticks every few seconds; a single
        // multi-hundred-second jump would hit the background power-pass
        // accrual clamp and under-credit, see `background-power-shipped`).
        let mut t = T0 + 120;
        while t < T0 + 660 {
            t = (t + 100).min(T0 + 660);
            w.tick(Some(&hex), true, t, Some("com.mojang.play"));
        }
        assert_eq!(
            w.bucket_suspensions(T0 + 660).unwrap(),
            vec!["com.mojang.play".to_string()],
            "spent only after the FULL cap+extra is used: {}",
            view(&w, T0 + 660, "play")
        );
        let v3 = view(&w, T0 + 660, "play");
        assert_eq!(v3["remainingSeconds"], 0);
        assert_eq!(v3["spent"], true);
    }

    /// A gift naming a group that does not exist in the ward's CURRENT
    /// `buckets` clause must not vanish — it falls back to the whole-device
    /// pool, exactly like a groupId-less gift, and must NOT reopen the
    /// (unrelated) spent bucket it happened to almost-name.
    #[test]
    fn an_unknown_group_gift_falls_back_to_the_device_and_never_touches_the_bucket() {
        let (mut w, hex) = bucket_warden(
            "unknown-group",
            Some(buckets_body(vec![play_bucket(Some(1), None)], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T0 + 60, Some("com.mojang.play"));
        assert_eq!(
            w.bucket_suspensions(T0 + 60).unwrap(),
            vec!["com.mojang.play".to_string()]
        );

        put_gift(&w, &hex, "misdirected", 10, Some("does-not-exist"));
        let before = w.time_left(T0 + 60).budget_secs;
        let d = w.tick(Some(&hex), true, T0 + 60, None);
        assert!(
            d[0].effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { minutes: 10 })),
            "the gift must still land somewhere: {:?}",
            d[0].effects
        );
        let after = w.time_left(T0 + 60).budget_secs;
        assert!(
            after > before,
            "an unknown group must fall back to the whole-device budget pool \
             (before={before}, after={after})"
        );
        assert_eq!(
            w.bucket_suspensions(T0 + 60).unwrap(),
            vec!["com.mojang.play".to_string()],
            "the unrelated bucket must stay exactly as spent as it was"
        );
    }

    /// An app outside every bucket is ordinary screen time: it credits no
    /// bucket meter and can never be bucket-suspended.
    #[test]
    fn a_non_bucketed_pkg_credits_nothing_and_never_suspends() {
        let (mut w, hex) = bucket_warden(
            "non-bucketed",
            Some(buckets_body(vec![play_bucket(Some(1), None)], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.other.app"));
        let d = w.tick(Some(&hex), true, T0 + 300, Some("com.other.app"));
        assert!(!locked(&d));

        let play = view(&w, T0 + 300, "play");
        assert_eq!(
            play["usedSeconds"], 0,
            "an unrelated app must credit nothing"
        );
        assert!(w.bucket_suspensions(T0 + 300).unwrap().is_empty());
    }

    /// A malformed `buckets` clause must suspend nothing — a cap that cannot
    /// be trusted must never confiscate an app the ward is entitled to.
    #[test]
    fn a_malformed_buckets_clause_suspends_nothing() {
        let (mut w, hex) = bucket_warden("malformed", None);
        w.child_clauses
            .put_child_clause(&hex, ClauseKind::Buckets.store_key(), 1, "not json at all")
            .expect("stored garbage");
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 3700, Some("com.mojang.play"));
        assert!(!locked(&d));
        assert!(w.bucket_suspensions(T0 + 3700).unwrap().is_empty());
        assert!(
            w.bucket_views_json(T0 + 3700).contains("\"buckets\":[]"),
            "an unreadable clause must show no buckets, not guess: {}",
            w.bucket_views_json(T0 + 3700)
        );
    }

    /// A paused set FAILS OPEN: the family still sees what was spent (the
    /// meter kept running while it was live), but nothing is confiscated once
    /// the guardian lifts the cap — even though the stored meter is already
    /// over it.
    #[test]
    fn a_paused_set_suspends_nothing_even_though_the_meter_is_already_spent() {
        let (mut w, hex) = bucket_warden(
            "paused",
            Some(buckets_body(vec![play_bucket(Some(1), None)], false)),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T0 + 61, Some("com.mojang.play"));
        assert_eq!(
            w.bucket_suspensions(T0 + 61).unwrap(),
            vec!["com.mojang.play".to_string()],
            "spent while live"
        );

        put_buckets(
            &w,
            &hex,
            &buckets_body(vec![play_bucket(Some(1), None)], true),
        );
        assert!(
            w.bucket_suspensions(T0 + 61).unwrap().is_empty(),
            "pausing must lift the confiscation immediately"
        );
        let play = view(&w, T0 + 61, "play");
        assert_eq!(
            play["limitSeconds"], 0,
            "paused reads as no day limit: {play}"
        );
        assert_eq!(play["remainingSeconds"], 0);
        assert_eq!(play["weekLimitSeconds"], -1, "paused: {play}");
        assert_eq!(play["weekRemainingSeconds"], -1);
        assert_eq!(play["capped"], false);
    }

    /// The `bucketViewsJson` shape's `-1` sentinels: a daily-only bucket must
    /// leave its week fields unset (never `0`, which would collide with
    /// "the week is used up"), and a weekly-only bucket must show ITS wall as
    /// the reported `limitSeconds`/`remainingSeconds` rather than a phantom
    /// zero from the missing day axis.
    #[test]
    fn bucket_views_json_reports_unset_sentinels_correctly() {
        let (mut w, hex) = bucket_warden(
            "sentinels",
            Some(buckets_body(
                vec![
                    json!({
                        "id": "daily-only", "label": "Daily", "apps": ["a.app"],
                        "dailyMinutes": 30,
                    }),
                    json!({
                        "id": "weekly-only", "label": "Weekly", "apps": ["b.app"],
                        "weeklyMinutes": 120,
                    }),
                ],
                false,
            )),
        );
        w.tick(Some(&hex), true, T0, None);

        let daily_only = view(&w, T0, "daily-only");
        assert_eq!(daily_only["limitSeconds"], 1800);
        assert_eq!(daily_only["weekLimitSeconds"], -1, "{daily_only}");
        assert_eq!(daily_only["weekRemainingSeconds"], -1, "{daily_only}");

        let weekly_only = view(&w, T0, "weekly-only");
        assert_eq!(
            weekly_only["limitSeconds"], 7200,
            "a weekly-only bucket shows its OWN wall, not a phantom zero: {weekly_only}"
        );
        assert_eq!(weekly_only["remainingSeconds"], 7200);
        assert_eq!(weekly_only["weekLimitSeconds"], 7200);
    }

    // --- Task 4: Android tolerance for the `cmdline:` identity form ---------
    //
    // `cmdline:` (charter-schedule's `is_cmdline_id`/`cmdline_needle`) names a
    // RUNNING PROCESS's command line, built for Linux's JVM-vs-launcher
    // problem (a renamed/swapped Minecraft launcher). On Android an identity
    // IS a package name and there is no launcher-vs-process ambiguity at
    // all — `cmdline:` is simply meaningless here. A charter that names one
    // anyway (authored on the Linux side of a cross-platform family, copied
    // by mistake, or just stale) must still validate, must never match a
    // real Android package (`bucket_for_app`/foreground attribution is exact
    // string equality — never a substring/heuristic search the way Linux's
    // flatpak-id recognition is), must never panic, and must never stop the
    // REST of the bucket from working.

    /// A bucket carrying both a `cmdline:` identity and a real Android
    /// package still validates, still credits/suspends the real package
    /// exactly as if the `cmdline:` entry were not there, and the `cmdline:`
    /// entry itself never matches any real foreground package — including
    /// one that happens to equal the bare NEEDLE `cmdline_needle` would
    /// extract, proving this is exact-string matching, never a substring
    /// search of the kind that bit Linux's flatpak-id recognition.
    #[test]
    fn a_cmdline_identity_in_a_bucket_never_matches_an_android_pkg_but_the_bucket_still_works() {
        let (mut w, hex) = bucket_warden(
            "cmdline-tolerant",
            Some(buckets_body(
                vec![json!({
                    "id": "play",
                    "label": "Play",
                    "apps": [
                        "com.mojang.play",
                        "cmdline:net.minecraft.client.main.Main",
                    ],
                    "dailyMinutes": 1,
                })],
                false,
            )),
        );

        // The clause VALIDATES (buckets_clause()/is_valid() accept it): the
        // real package still credits and, once its own cap is spent, still
        // suspends — exactly as if the cmdline: entry were never listed.
        // `bucket_suspensions` echoes back the WHOLE spent bucket's app list
        // (Kotlin then suspends each by name), so the inert `cmdline:` string
        // rides along in the list too — same as it would for a second real
        // package sharing the group. That is harmless: no installed Android
        // package is ever literally named `cmdline:…`, so suspending "it" is
        // a no-op, never a real app.
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 61, Some("com.mojang.play"));
        assert!(!locked(&d), "the DEVICE must stay unlocked");
        let suspended = w.bucket_suspensions(T0 + 61).unwrap();
        assert!(
            suspended.contains(&"com.mojang.play".to_string()),
            "the real package still spends and suspends normally: {suspended:?}"
        );
        assert_eq!(
            suspended.len(),
            2,
            "just the bucket's own two listed identities, nothing else swept in: {suspended:?}"
        );
        let play = view(&w, T0 + 61, "play");
        assert_eq!(
            play["usedSeconds"], 61,
            "only the real package's play time was credited, no crash reading the view: {play}"
        );

        // A foreground pkg equal to the bare NEEDLE (what `cmdline_needle`
        // would extract from the identity, minus the `cmdline:` prefix) must
        // NOT be treated as a match either — Android attribution never does
        // prefix/substring reasoning on identities, only exact equality.
        let before = w.bucket_suspensions(T0 + 61).unwrap();
        w.tick(
            Some(&hex),
            true,
            T0 + 61,
            Some("net.minecraft.client.main.Main"),
        );
        assert_eq!(
            w.bucket_suspensions(T0 + 61).unwrap(),
            before,
            "a foreground pkg equal to the cmdline needle must not match the cmdline: identity"
        );
        // And it must not have been silently credited into the bucket either.
        let play_after = view(&w, T0 + 61, "play");
        assert_eq!(
            play_after["usedSeconds"], 61,
            "the bare needle must credit nothing: {play_after}"
        );
    }

    /// A bucket made up ENTIRELY of a `cmdline:` identity (no real Android
    /// package in it at all — the degenerate case of a Linux-authored
    /// bucket landing on an Android ward) still validates and metering
    /// simply never fires for it: no crash, no suspension, nothing credited.
    #[test]
    fn a_bucket_that_is_only_a_cmdline_identity_validates_and_meters_nothing() {
        let (mut w, hex) = bucket_warden(
            "cmdline-only",
            Some(buckets_body(
                vec![json!({
                    "id": "play",
                    "label": "Play",
                    "apps": ["cmdline:net.minecraft.client.main.Main"],
                    "dailyMinutes": 1,
                })],
                false,
            )),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 3700, Some("com.mojang.play"));
        assert!(!locked(&d), "no crash, no lock");
        assert!(
            w.bucket_suspensions(T0 + 3700).unwrap().is_empty(),
            "a cmdline-only bucket has no real Android package to suspend"
        );
        let play = view(&w, T0 + 3700, "play");
        assert_eq!(
            play["usedSeconds"], 0,
            "an unmatchable identity credits nothing: {play}"
        );
        assert_eq!(play["spent"], false);
    }

    /// `unrecognisedTodaySecs` (STATUS) and `AppRef.userInstalled` are
    /// Linux-only concepts (the JVM-vs-launcher unrecognised-process counter,
    /// and the ward-writable `.desktop`-scan inventory flag respectively) —
    /// Android has no equivalent scan and never stamps either field. STATUS
    /// must omit them (absent, not a zero/false value pretending to mean
    /// something), and reading an inventory payload that happens to carry a
    /// `userInstalled` key (e.g. copied from a cross-platform export) must
    /// not crash `set_installed_apps`.
    #[test]
    fn unrecognised_secs_and_user_installed_are_absent_from_android_status() {
        let (mut w, hex) = bucket_warden("android-omits", None);
        w.set_installed_apps(r#"[{"pkg":"com.mojang.play","label":"Minecraft"}]"#);
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T0 + 60, Some("com.mojang.play"));

        let status = w.build_status(T0 as u64 + 60).expect("STATUS must build");
        assert!(
            status.unrecognised_today_secs.is_none(),
            "Android never stamps unrecognisedTodaySecs: {status:?}"
        );
        let json = status.to_json();
        assert!(
            !json.contains("unrecognisedTodaySecs"),
            "must be absent from the wire, not a zero: {json}"
        );
        assert!(!json.contains("userInstalled"), "wire: {json}");

        let apps = status.apps.expect("the inventory rides STATUS");
        assert_eq!(apps[0].user_installed, None, "Android never sets it");

        // A cross-platform-looking payload that DOES carry `userInstalled`
        // must still parse without crashing `set_installed_apps` — it is
        // simply an additive, optional field on the shared `AppRef` shape.
        w.set_installed_apps(
            r#"[{"pkg":"com.mojang.play","label":"Minecraft","userInstalled":true}]"#,
        );
        let status2 = w
            .build_status(T0 as u64 + 60)
            .expect("STATUS must still build");
        let apps2 = status2.apps.expect("the inventory still rides STATUS");
        assert_eq!(
            apps2[0].user_installed,
            Some(true),
            "a supplied userInstalled value parses fine, it's just never Android's OWN doing"
        );
    }

    /// The mirror image of the test just above: `unrecognisedTodaySecs` is
    /// Linux-only and Android never stamps it, but out-of-hours use (spec
    /// 2026-08-03) is the REVERSE — the `alwaysavailable` clause that
    /// produces it exists only on Android, so this is the ONE platform that
    /// ever stamps `outOfHoursTodaySecs`/`outOfHoursWeekSecs`/
    /// `outOfHoursNightsWeek`. Pins that once the ledger's out-of-hours
    /// meter is genuinely non-zero, STATUS carries all three, camelCase, on
    /// the wire.
    #[test]
    fn android_stamps_out_of_hours_once_the_ledger_is_non_zero() {
        let (mut w, hex) = bucket_warden("android-out-of-hours", None);
        // A schedule closed by T0 (17:00 UTC / 18:00 BST Monday) every week —
        // the ward is schedule-locked for the whole test.
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::Schedule.store_key(),
                1,
                &json!({"v":1,"tz":"Europe/London","issuedAt":1,
                        "weekly":{"mon":[{"start":"07:00","end":"16:00"}]}})
                .to_string(),
            )
            .expect("stored schedule");
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::AlwaysAvailable.store_key(),
                1,
                &json!({"v":1,"issuedAt":1,"apps":[{"pkg":"com.mojang.play"}]}).to_string(),
            )
            .expect("stored alwaysavailable");

        // First tick establishes the ledger (the interval a tick credits is
        // since the PRIOR tick, same idiom as every other accrual test here).
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 300, Some("com.mojang.play"));
        assert!(locked(&d), "the window closed at 16:00; T0 is 18:00 BST");

        let status = w.build_status(T0 as u64 + 300).expect("STATUS must build");
        assert_eq!(
            status.out_of_hours_today_secs,
            Some(300),
            "Android DOES stamp outOfHoursTodaySecs: {status:?}"
        );
        assert_eq!(status.out_of_hours_week_secs, Some(300));
        assert_eq!(status.out_of_hours_nights_week, Some(1));
        let json = status.to_json();
        assert!(json.contains("\"outOfHoursTodaySecs\":300"), "{json}");
        assert!(json.contains("\"outOfHoursWeekSecs\":300"), "{json}");
        assert!(json.contains("\"outOfHoursNightsWeek\":1"), "{json}");
    }

    // --- review round 1 fixes (2026-08-02) ------------------------------------

    /// CRITICAL: a buckets-only ward (no schedule clause, no budget clause —
    /// nothing but "Play is an hour a day") is a routine charter, not a
    /// degenerate one: MyCharter signs only the dimensions that changed.
    /// Metering, suspension, the ward's own view, STATUS groups, and
    /// `configured` must all work exactly as when a budget clause happens to
    /// also be present — before this fix `tick()` went inert before
    /// `ensure_ledgers` ever ran, so a buckets-only charter silently never
    /// metered at all.
    #[test]
    fn a_buckets_only_ward_is_metered_suspended_and_reported() {
        let (mut w, hex) = bucket_only_warden(
            "liveness",
            buckets_body(vec![play_bucket(Some(1), None)], false),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        let d = w.tick(Some(&hex), true, T0 + 61, Some("com.mojang.play"));
        assert!(
            !locked(&d),
            "no schedule/budget clause at all means the DEVICE stays unlocked"
        );
        assert!(
            d[0].configured,
            "a buckets-only charter is a real, signed charter — configured must be true"
        );

        assert_eq!(
            w.bucket_suspensions(T0 + 61).unwrap(),
            vec!["com.mojang.play".to_string()],
            "the daily cap must close the bucket even with no other clause in force"
        );
        let play = view(&w, T0 + 61, "play");
        assert_eq!(play["usedSeconds"], 61);
        assert_eq!(play["spent"], true);

        let status = w.build_status(T0 as u64 + 61).expect("STATUS must build");
        let groups = status
            .groups
            .expect("STATUS must report groups for a buckets-only ward");
        let play_group = groups
            .iter()
            .find(|g| g.id == "play")
            .expect("the play group must be in STATUS");
        assert_eq!(
            play_group.day_secs, 61,
            "STATUS groups must meter even with no budget clause"
        );
    }

    /// CRITICAL (Task 9 round): `time_left()` carried the SAME pre-fourth-
    /// condition inert check `tick()` had before the round-1 fix, but never
    /// got the matching correction — a buckets-only ward's mirror/widget
    /// rendered `known: false` ("unmanaged/unknown") even while the bucket
    /// itself was live and metering correctly. The whole-device view must
    /// come back known+unlocked+unbounded (spending a bucket never locks the
    /// device), so the mirror can show the group rows without a false
    /// "waiting to hear from your guardian" banner on top of them.
    #[test]
    fn time_left_is_known_for_a_buckets_only_ward() {
        let (mut w, hex) = bucket_only_warden(
            "time-left-liveness",
            buckets_body(vec![play_bucket(Some(60), None)], false),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));

        let tl = w.time_left(T0);
        assert!(
            tl.known,
            "a buckets-only ward is a real, signed charter — time_left must be known"
        );
        assert!(
            !tl.locked,
            "no schedule/budget clause means the whole device stays unlocked"
        );
        assert_eq!(tl.effective_secs, -1, "unbounded at the device level");
        assert_eq!(tl.reason, "none");
    }

    /// IMPORTANT: pausing the ONLY clause a buckets-only ward has must not
    /// make the ward look unpaired/unconfigured again — `configured` latches
    /// on ANY valid buckets clause ever seen (I22-style), and a paused set is
    /// still a stored clause the mirror should show (fields zeroed, nothing
    /// suspended), not silence.
    #[test]
    fn a_paused_buckets_only_clause_stays_configured_and_suspends_nothing() {
        let (mut w, hex) = bucket_only_warden(
            "paused-only-liveness",
            buckets_body(vec![play_bucket(Some(60), None)], true),
        );
        let d = w.tick(Some(&hex), true, T0, Some("com.mojang.play"));
        assert!(
            d[0].configured,
            "a paused-but-valid buckets clause is still a real charter"
        );
        assert!(!locked(&d), "pausing never locks the device");
        assert!(
            w.bucket_suspensions(T0).unwrap().is_empty(),
            "a paused set confiscates nothing"
        );

        let tl = w.time_left(T0);
        assert!(
            tl.known,
            "a paused-but-present buckets clause is still a liveness signal"
        );
        assert!(!tl.locked);
    }

    /// CRITICAL (Task 9 round): `schedule_view()` — the D8 "Your charter"
    /// mirror BOTH the phone screen and the home-screen widget render from —
    /// carried its OWN, independent copy of the same pre-fourth-condition
    /// liveness gate `time_left()` had, still unfixed. A buckets-only ward
    /// saw "No charter set yet" headlined directly above its own correctly-
    /// metered named-times rows. `secondsLeft` must also come back as the
    /// `-1` "unbounded" sentinel here, never a clamped `0` — the whole
    /// device has no time wall to count down at all when only a named-times
    /// bucket is in force, and `0` reads as "about to lock any second".
    #[test]
    fn schedule_view_is_populated_and_unbounded_for_a_buckets_only_ward() {
        let (mut w, hex) = bucket_only_warden(
            "schedule-view-liveness",
            buckets_body(vec![play_bucket(Some(60), None)], false),
        );
        w.tick(Some(&hex), true, T0, Some("com.mojang.play"));

        let raw = w.schedule_view(T0);
        assert!(
            !raw.is_empty(),
            "a buckets-only ward is a real, signed charter — the D8 mirror must not read \"\""
        );
        let view: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            view["locked"], false,
            "spending a bucket never locks the device"
        );
        assert_eq!(
            view["secondsLeft"], -1,
            "no whole-device wall at all: unbounded, not a clamped 0: {view}"
        );
        assert_eq!(view["minutesLeft"], -1, "{view}");
    }

    /// IMPORTANT: the bucket meter's week key must roll on the BUCKETS
    /// clause's own tz + weekStart when no budget clause overrides it —
    /// mirrors charterd's `MultiChildEnforcer::tick_attributed` `usage_tz`
    /// precedence exactly (budget wins when in force; else the buckets
    /// clause's own tz/weekStart; else the ordinary fallback). Before this
    /// fix the ledger always used `enforcement_tz_of(schedule, budget)` +
    /// Monday, so a buckets-only family that chose "week starts Sunday" in a
    /// non-UTC tz had it silently ignored.
    #[test]
    fn the_buckets_clauses_own_tz_and_week_start_govern_the_bucket_week_roll() {
        // Auckland Sunday 2026-06-28 00:00 NZST = 2026-06-27 12:00 UTC — still
        // SATURDAY in UTC across this whole timeline, so a tz=UTC/weekStart=Mon
        // fallback would see NO rollover at all here; only reading the buckets
        // clause's OWN tz+weekStart rolls the week at the right instant. Each
        // gap stays under `MAX_TICK_ELAPSED_SECS` (300s, the background-power
        // accrual clamp) so the elapsed credited is exactly what it looks like.
        const BOUNDARY: i64 = 1_782_561_600; // Sun 2026-06-28 00:00 NZST
        const T1: i64 = BOUNDARY - 250; // Sat 2026-06-27 11:55:50 UTC
        const T2: i64 = T1 + 150; // BOUNDARY - 100, still Saturday everywhere
        const T3: i64 = T2 + 220; // BOUNDARY + 120, crosses into Sunday NZST

        let body = json!({
            "v": 1,
            "buckets": [{
                "id": "play",
                "label": "Play",
                "apps": ["com.mojang.play"],
                "weeklyMinutes": 200,
            }],
            "tz": "Pacific/Auckland",
            "weekStart": "sun",
            "issuedAt": 1,
        });
        let (mut w, hex) = bucket_only_warden("tz-precedence", body);

        w.tick(Some(&hex), true, T1, Some("com.mojang.play"));
        w.tick(Some(&hex), true, T2, Some("com.mojang.play"));
        let before = view(&w, T2, "play");
        assert_eq!(
            before["weekRemainingSeconds"],
            12_000 - 150,
            "150s spent before the Auckland-Sunday boundary: {before}"
        );

        w.tick(Some(&hex), true, T3, Some("com.mojang.play"));
        let after = view(&w, T3, "play");
        assert_eq!(
            after["weekRemainingSeconds"],
            12_000 - 220,
            "the week must have ROLLED at Sunday-in-Auckland, so only THIS \
             tick's 220s counts — a Monday/UTC default would instead show \
             12000-(150+220)=11630 (the pre-boundary 150s still counted): {after}"
        );
    }
}

/// The boot-gap watch (S1): the warden counting the boots it did NOT run
/// through, which is the only trace an Android safe-mode session leaves.
#[cfg(test)]
mod boot_watch_tests {
    use super::*;

    /// A real warden on a temp base dir, with a ward but no relay.
    fn warden(tag: &str) -> Warden {
        let base =
            std::env::temp_dir().join(format!("charter-boot-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        w.subject = Some(charter_primitives::PubKey::from_bytes([0x11; 32]));
        w
    }

    /// Reopen the SAME base dir, as a process restart would.
    fn restart(w: &Warden) -> Warden {
        let mut n = Warden::init(w.base.to_str().unwrap(), "enforce", 1).expect("warden");
        n.subject = w.subject;
        n
    }

    #[test]
    fn a_first_run_takes_a_baseline_and_accuses_nobody() {
        let mut w = warden("first");
        // A phone that was used for a year before Charter arrived shows up
        // with a high count; that history is not ours to report on.
        w.note_boot(412, 1_000);
        assert_eq!(w.enforcement_gap(), None, "a baseline is not a gap");
        assert_eq!(w.boot_watch.last_boot_count, 412);
    }

    #[test]
    fn an_ordinary_reboot_is_not_a_gap() {
        let mut w = warden("ordinary");
        w.note_boot(10, 1_000);
        let mut w = restart(&w);
        w.note_boot(11, 2_000);
        assert_eq!(w.enforcement_gap(), None);
    }

    #[test]
    fn a_service_restart_inside_one_boot_is_not_a_gap() {
        let mut w = warden("service");
        w.note_boot(10, 1_000);
        // START_STICKY, a crash-restart, an in-place update: same boot.
        w.note_boot(10, 1_100);
        w.note_boot(10, 1_200);
        assert_eq!(w.enforcement_gap(), None);
    }

    /*
     * THE case this exists for. A safe-mode session is two boots — one into
     * safe mode, one back out — and the warden runs through neither, so it
     * comes back to a counter two ahead of the one it left.
     */
    #[test]
    fn a_safe_mode_holiday_is_counted_and_stamped_on_status() {
        let mut w = warden("safemode");
        w.note_boot(10, 1_000);
        let mut w = restart(&w);
        w.note_boot(12, 5_000);
        let gap = w.enforcement_gap().expect("the holiday is reported");
        assert_eq!(gap.unexplained_boots, 1, "boot 11 happened without us");
        assert_eq!(
            gap.last_noticed_at, 5_000,
            "when we NOTICED — nothing was running when it began"
        );
        let status = w.build_status(5_000).expect("status");
        assert_eq!(status.enforcement_gap, Some(gap));
    }

    #[test]
    fn gaps_accumulate_and_survive_a_restart() {
        let mut w = warden("accumulate");
        w.note_boot(10, 1_000);
        let mut w = restart(&w);
        w.note_boot(12, 2_000);
        let mut w = restart(&w);
        w.note_boot(14, 3_000);
        assert_eq!(w.enforcement_gap().unwrap().unexplained_boots, 2);
        // Nothing clears it: a counter a ward can reset by waiting is not a
        // counter. Ordinary boots after the fact keep the tally.
        let mut w = restart(&w);
        w.note_boot(15, 4_000);
        let gap = w.enforcement_gap().expect("still reported");
        assert_eq!(gap.unexplained_boots, 2);
        assert_eq!(gap.last_noticed_at, 3_000, "the NOTICE time does not move");
    }

    /*
     * A counter that went backwards is the platform's, not the ward's: a wipe
     * or a restore reset it. Re-baseline rather than report the difference as
     * hundreds of unwarded boots.
     */
    #[test]
    fn a_reset_boot_counter_rebaselines_instead_of_crying_wolf() {
        let mut w = warden("rebaseline");
        w.note_boot(400, 1_000);
        let mut w = restart(&w);
        w.note_boot(2, 2_000);
        assert_eq!(w.enforcement_gap(), None);
        assert_eq!(w.boot_watch.last_boot_count, 2);
    }

    /*
     * A device whose platform keeps no BOOT_COUNT reads 0. An absent counter
     * must never manufacture an accusation — nor destroy a real tally already
     * earned on a device that used to report one.
     */
    #[test]
    fn an_absent_boot_counter_reports_nothing() {
        let mut w = warden("absent");
        w.note_boot(0, 1_000);
        w.note_boot(0, 2_000);
        assert_eq!(w.enforcement_gap(), None);
        let status = w.build_status(2_000).expect("status");
        assert_eq!(status.enforcement_gap, None, "absent, not a zero");
    }
}

/// The 2026-09-27 parity ports from the Linux warden and the shared core:
/// H3/G-4 (a malformed budget locks), M7 (an unreadable replay floor
/// refuses), M6 (a machine key that will not load degrades, never fails
/// init), unknown clause versions for the kinds this crate parses itself,
/// G-7 (typed ask refusals), G-8 (the lock copy shows the enforced cap) and
/// the STATUS relay-health / version / clock-step fields.
#[cfg(test)]
mod parity_port_tests {
    use super::*;
    use charter_proto::ClauseKind;
    use charter_verify::test_support::{ClauseBuilder, TestGuardian};
    use serde_json::json;

    // Mon 2026-06-29 18:00 BST.
    const NOW: i64 = 1_782_752_400;

    fn temp_base(label: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "charter-jni-parity-{}-{}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// A warden paired (no relays) to a fresh guardian and ward.
    fn paired(tag: &str) -> (Warden, String, PathBuf, TestGuardian) {
        let base = temp_base(tag);
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x61);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        (w, ward.pubkey().to_hex(), base, guardian)
    }

    fn put(w: &Warden, subj: &str, kind: ClauseKind, body: serde_json::Value) {
        assert!(w
            .child_clauses
            .put_child_clause(subj, kind.store_key(), 1, &body.to_string())
            .unwrap());
    }

    // ---- H3 / G-4 ---------------------------------------------------------

    /// A budget-only ward whose stored budget will not parse. The replica
    /// read it as "no cap", and with no schedule the tick then took the
    /// INERT path: configured false, nothing enforced at all. Through the
    /// shared resolver it is the fail-safe budget — paused at 0/0 — so the
    /// ward locks, the charter stays configured, and STATUS says so.
    #[test]
    fn a_malformed_budget_locks_a_budget_only_ward() {
        let (mut w, subj, base, _) = paired("malformed-budget");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": "lots", "issuedAt": 1}),
        );
        let d = w.tick(Some(&subj), true, NOW, None);
        assert!(d[0].configured, "a present budget is a charter, not inert");
        assert!(d[0].locked, "an unreadable cap is zero, not unlimited");
        assert_eq!(d[0].reason, "budget");
        // The synthesised budget carries no tz of its own; the ledger keeps a
        // real one rather than being re-keyed onto "".
        assert!(!w.ledger_tz.is_empty());
        let tl = w.time_left(NOW);
        assert!(tl.known && tl.locked);
        let status = w.build_status(NOW as u64).expect("status");
        assert!(status.locked);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The resolver itself: exactly core's answer, tz filled from the ledger.
    #[test]
    fn resolve_effective_is_the_shared_resolver() {
        let bad_budget = vec![(ClauseKind::Budget.store_key(), "{\"v\":1".to_string())];
        let (s, b) = resolve_effective(&ChildClauses::from(bad_budget.clone()), "Europe/London");
        assert!(s.is_none());
        let b = b.expect("fail-safe budget");
        assert_eq!(b.paused, Some(true));
        assert_eq!((b.daily_minutes, b.weekly_minutes), (Some(0), Some(0)));
        assert_eq!(b.tz, "Europe/London", "unresolved tz takes the fallback");

        // A readable sibling's tz wins over the fallback.
        let mixed = vec![
            (
                ClauseKind::Schedule.store_key(),
                json!({"v":1,"tz":"Asia/Tokyo","weekly":{},"issuedAt":1}).to_string(),
            ),
            (ClauseKind::Budget.store_key(), "not json".to_string()),
        ];
        let (s, b) = resolve_effective(&ChildClauses::from(mixed.clone()), "UTC");
        assert_eq!(s.unwrap().tz, "Asia/Tokyo");
        assert_eq!(b.unwrap().tz, "Asia/Tokyo");

        // A non-time clause alone governs nothing.
        let content_only = vec![(ClauseKind::Gift.store_key(), "{}".to_string())];
        assert_eq!(
            resolve_effective(&ChildClauses::from(content_only.clone()), "UTC"),
            (None, None)
        );
    }

    // ---- M7 ---------------------------------------------------------------

    /// An unreadable replay floor refuses the clause (the broker's rule),
    /// rather than verifying it against no floor at all.
    #[test]
    fn an_unreadable_replay_floor_refuses_the_clause() {
        let (mut w, subj, base, guardian) = paired("floor");
        let dir = base.join("children").join(&subj).join("clauses");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", ClauseKind::Budget.store_key())),
            b"{torn",
        )
        .unwrap();
        let ward = PubKey::from_hex(&subj).unwrap();
        let ev = ClauseBuilder::budget(5)
            .subject(ward)
            .body(json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 60, "issuedAt": 5}))
            .build(&guardian);
        let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), NOW as u64);
        assert!(!res.accepted);
        assert_eq!(res.reason, "replay floor unreadable");
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- M6 ---------------------------------------------------------------

    /// A machine key that will not load (here: replaced by a symlink, which
    /// the signer refuses to use or replace) must not stop the warden
    /// existing. It comes up degraded: the cached clauses go on being
    /// enforced, pairing is refused, polling says why — and once the key is
    /// back, the next poll picks the SAME identity up again.
    #[test]
    fn an_unloadable_machine_key_degrades_and_keeps_enforcing() {
        let (w, subj, base, _) = paired("m6");
        let machine_before = w.machine_pubkey_hex();
        put(
            &w,
            &subj,
            ClauseKind::Schedule,
            json!({"v": 1, "tz": "Europe/London", "weekly": {}, "paused": true, "issuedAt": 1}),
        );
        drop(w);

        let key = base.join("machine.key");
        let saved = base.join("machine.key.saved");
        std::fs::rename(&key, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &key).unwrap();

        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20)
            .expect("init must never fail on the machine key");
        assert!(w.transport_unavailable());
        let init = w.init_result();
        assert!(init.transport_unavailable && init.key_error.is_some());
        assert!(init.paired, "the pairing on disk is still read");

        // Still enforcing what it had.
        let d = w.tick(Some(&subj), true, NOW, None);
        assert!(
            d[0].configured && d[0].locked,
            "cached clause still enforced"
        );
        assert_eq!(
            w.build_status(NOW as u64).unwrap().transport_unavailable,
            Some(true)
        );

        // Nothing can be pinned to a zero identity.
        assert!(w.pair("bunker://00?relay=wss://relay.example", 1).is_err());
        assert!(w.set_pairing(&"1".repeat(64), &subj).is_err());

        let lock = Mutex::new(Some(w));
        let r = poll_once_locked(&lock, NOW as u64);
        assert!(!r.polled);
        assert!(r.reason.contains("machine key"), "reason: {}", r.reason);

        // The key comes back: the next poll reloads the same identity.
        std::fs::remove_file(&key).unwrap();
        std::fs::rename(&saved, &key).unwrap();
        let _ = poll_once_locked(&lock, NOW as u64 + 15);
        let g = lock.lock().unwrap();
        let w = g.as_ref().unwrap();
        assert!(!w.transport_unavailable());
        assert_eq!(w.machine_pubkey_hex(), machine_before);
        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- F1 / F2: an unreadable store is not an empty one -----------------

    /// Swap a stored clause for a directory, so the next read is an IO error
    /// (EISDIR) rather than "absent" — the shape of an EIO at the wrong moment.
    fn make_unreadable(base: &Path, subj: &str, kind: ClauseKind) {
        let file = base
            .join("children")
            .join(subj)
            .join("clauses")
            .join(format!("{}.json", kind.store_key()));
        let _ = std::fs::remove_file(&file);
        std::fs::create_dir_all(&file).unwrap();
    }

    /// An update clause that will not read leaves the install queue alone: a
    /// refused update keeps its back-off rather than being dropped and parked
    /// afresh once the clause reads again.
    #[test]
    fn an_unreadable_update_clause_keeps_the_queue_and_its_back_off() {
        let (mut w, subj, base, _) = paired("update-unreadable");
        let sha_a = "a".repeat(64);
        put(
            &w,
            &subj,
            ClauseKind::Update,
            json!({
                "v": 1, "packageName": "org.forgesworn.charter", "versionCode": 21,
                "versionName": "0.21.0", "url": "https://example.org/a.apk",
                "apkSha256": sha_a, "signerCertSha256": "b".repeat(64),
            }),
        );
        w.check_self_update(1_000);
        assert_eq!(w.drain_installs(1_000).len(), 1);
        w.install_result(&sha_a, "terminal", "the app isn't compatible");
        let before = w.installs.get(&sha_a).expect("queued");
        assert!(before.terminal && before.retry_at.is_some());

        make_unreadable(&base, &subj, ClauseKind::Update);
        w.check_self_update(1_001);
        let after = w
            .installs
            .get(&sha_a)
            .expect("kept through the failed read");
        assert_eq!(after.retry_at, before.retry_at, "back-off kept");
        assert!(after.terminal);
        assert_eq!(after.attempts, before.attempts);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One unreadable clause of an unrelated kind no longer holds the ward:
    /// the budget still meters and locks, across a restart too, and STATUS
    /// names the kind instead of falling silent.
    #[test]
    fn an_unreadable_unrelated_clause_leaves_the_rest_enforced() {
        let (mut w, subj, base, guardian) = paired("unreadable-unrelated");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 1, "issuedAt": 1}),
        );
        put(
            &w,
            &subj,
            ClauseKind::Lifeline,
            json!({"v": 1, "issuedAt": 1, "numbers": []}),
        );
        make_unreadable(&base, &subj, ClauseKind::Lifeline);
        let _ = w.tick(Some(&subj), true, NOW, None);
        let d = w.tick(Some(&subj), true, NOW + 30, None);
        assert!(!d[0].locked);
        assert!(d[0].configured);
        let d = w.tick(Some(&subj), true, NOW + 70, None);
        assert!(d[0].locked, "the budget still meters and locks");
        let status = w
            .build_status(NOW as u64 + 70)
            .expect("STATUS still builds");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert_eq!(v["unreadableClauses"], json!(["lifeline"]));
        // A restart: still locked, still configured.
        drop(w);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let d = w2.tick(Some(&subj), true, NOW + 80, None);
        assert!(d[0].locked, "a restart does not open it");
        assert!(d[0].configured);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An unreadable time clause locks (the resolver's fail-safe), even on a
    /// fresh start where nothing was held.
    #[test]
    fn an_unreadable_time_clause_locks_even_after_a_restart() {
        let (mut w, subj, base, guardian) = paired("unreadable-budget");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        assert!(!w.tick(Some(&subj), true, NOW, None)[0].locked);
        make_unreadable(&base, &subj, ClauseKind::Budget);
        drop(w);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let d = w2.tick(Some(&subj), true, NOW + 10, None);
        assert!(d[0].locked, "an unreadable budget fail-safes");
        assert!(d[0].configured);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ledger that cannot be read is held and never written over; one that
    /// reads but will not decode is kept aside before a fresh one starts.
    #[test]
    fn an_unreadable_ledger_is_never_overwritten() {
        let (mut w, subj, base, guardian) = paired("ledger-unreadable");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        let _ = w.tick(Some(&subj), true, NOW + 60, None);
        drop(w);
        // Not UTF-8: the read fails, so it is not "absent".
        let usage = base.join("usage.json");
        let bad: &[u8] = &[0xff, 0xfe, 0x00, 0x7b];
        std::fs::write(&usage, bad).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        for t in [70, 80, 90] {
            let d = w2.tick(Some(&subj), true, NOW + t, None);
            assert_eq!(d[0].reason, "none", "inside the grace");
        }
        assert!(w2.usage_stand_in, "only a stand-in, never the stored one");
        assert_eq!(std::fs::read(&usage).unwrap(), bad, "never overwritten");
        // Damaged for good: kept aside, then a fresh ledger.
        std::fs::write(&usage, b"{not a ledger").unwrap();
        let _ = w2.tick(Some(&subj), true, NOW + 100, None);
        assert!(w2.usage.is_some());
        let aside = base.join(format!("usage.json.bad-{}", NOW + 100));
        assert_eq!(std::fs::read(&aside).unwrap(), b"{not a ledger");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An upgrade from a build without the latch file adopts the stored
    /// charter at init, so a store that will not be walked on the first tick
    /// still reads as configured; and that tick says it is only holding.
    #[test]
    fn an_upgrade_latches_from_the_stored_charter_and_a_held_tick_says_so() {
        let (mut w, subj, base, guardian) = paired("latch-upgrade");
        put(
            &w,
            &subj,
            ClauseKind::Apps,
            json!({"v": 1, "issuedAt": 1, "posture": "blocklist", "blocked": ["com.x"]}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        drop(w);
        std::fs::remove_file(ever_configured_path(&base)).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        assert!(w2.ever_configured, "latched at init");
        assert!(ever_configured_path(&base).exists(), "and kept");
        // The ward's clause directory will not be walked: the tick holds.
        let dir = base.join("children").join(&subj).join("clauses");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
        let d = w2.tick(Some(&subj), true, NOW + 10, None);
        assert!(d[0].configured);
        assert!(d[0].held);
        let v = serde_json::to_value(&d[0]).unwrap();
        assert_eq!(v["held"], json!(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A grant to a ward already past a lowered allowance buys the minutes it
    /// says, whether it is an ask, a gift or a Free-typed grant.
    #[test]
    fn a_grant_past_a_lowered_allowance_buys_its_minutes() {
        use charter_spine::multi_child::PendingExtension;
        for how in ["ask", "gift", "free"] {
            let (mut w, subj, base, _) = paired(&format!("baseline-{how}"));
            put(
                &w,
                &subj,
                ClauseKind::Budget,
                json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
            );
            // 90 minutes used.
            let mut t = NOW - 2 * 3600;
            let _ = w.tick(Some(&subj), true, t, None);
            for _ in 0..18 {
                t += 300;
                let _ = w.tick(Some(&subj), true, t, None);
            }
            assert_eq!(w.usage.as_ref().unwrap().used_today(t), 90 * 60);
            // The guardian lowers it to an hour.
            assert!(w
                .child_clauses
                .put_child_clause(
                    &subj,
                    ClauseKind::Budget.store_key(),
                    2,
                    &json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 60, "issuedAt": 2})
                        .to_string(),
                )
                .unwrap());
            let d = w.tick(Some(&subj), true, t + 1, None);
            assert!(d[0].locked, "{how}: past the new allowance");
            match how {
                "gift" => put(
                    &w,
                    &subj,
                    ClauseKind::Gift,
                    json!({"v": 1, "issuedAt": NOW as u64 - 3 * 3600, "id": "g1",
                           "minutes": 15, "expiresAt": NOW as u64 + 6 * 3600}),
                ),
                _ => w.inbox.lock().unwrap().push(PendingExtension {
                    req_id: format!("req-{how}"),
                    minutes: 15,
                    dim: (how == "ask").then_some(charter_schedule::Dimension::Budget),
                    bucket_id: None,
                    time_id: (how == "free").then(|| "free".to_string()),
                    at: t + 2,
                }),
            }
            let d = w.tick(Some(&subj), true, t + 2, None);
            assert!(!d[0].locked, "{how}: the grant opens it");
            assert!(
                (14 * 60..=15 * 60).contains(&d[0].remaining_secs),
                "{how}: fifteen minutes, got {}",
                d[0].remaining_secs
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// An extension that lands between ticks is not charged for the part of
    /// the interval before it arrived.
    #[test]
    fn a_grant_is_not_charged_for_time_before_it_arrived() {
        use charter_spine::multi_child::PendingExtension;
        let (mut w, subj, base, _) = paired("arrival");
        // Closed at 18:00 on a Monday.
        put(
            &w,
            &subj,
            ClauseKind::Schedule,
            json!({"v": 1, "tz": "Europe/London",
                   "weekly": {"mon": [{"start": "08:00", "end": "09:00"}]}, "issuedAt": 1}),
        );
        assert!(w.tick(Some(&subj), false, NOW, None)[0].locked);
        w.inbox.lock().unwrap().push(PendingExtension {
            req_id: "late".into(),
            minutes: 10,
            dim: Some(charter_schedule::Dimension::Schedule),
            bucket_id: None,
            time_id: None,
            at: NOW + 290,
        });
        let d = w.tick(Some(&subj), false, NOW + 300, None);
        assert!(!d[0].locked);
        let left = w.extension.as_ref().unwrap().schedule_extra_secs(NOW + 300);
        assert_eq!(left, 600 - 10, "charged only since it arrived");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The extension ledger follows a changed tz, live and after a restart: a
    /// grant given at 23:30 London is still good at 00:30 London once the
    /// charter has moved to New York, where it is still the same evening.
    #[test]
    fn an_extension_follows_a_changed_timezone() {
        use charter_spine::multi_child::PendingExtension;
        for restart in [false, true] {
            let (mut w, subj, base, guardian) = paired(&format!("ext-tz-{restart}"));
            put(
                &w,
                &subj,
                ClauseKind::Budget,
                json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 1, "issuedAt": 1}),
            );
            // Mon 23:30 BST.
            let late = NOW + 5 * 3600 + 1800;
            let _ = w.tick(Some(&subj), true, late, None);
            let _ = w.tick(Some(&subj), true, late + 120, None);
            w.inbox.lock().unwrap().push(PendingExtension {
                req_id: "eve".into(),
                minutes: 120,
                dim: Some(charter_schedule::Dimension::Budget),
                bucket_id: None,
                time_id: None,
                at: late + 121,
            });
            assert!(!w.tick(Some(&subj), true, late + 121, None)[0].locked);
            assert!(w
                .child_clauses
                .put_child_clause(
                    &subj,
                    ClauseKind::Budget.store_key(),
                    2,
                    &json!({"v": 1, "tz": "America/New_York", "dailyMinutes": 1, "issuedAt": 2})
                        .to_string(),
                )
                .unwrap());
            if restart {
                drop(w);
                w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
                w.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
            }
            // Tue 00:30 BST, still Mon 19:30 in New York.
            let after = late + 3600;
            let _ = w.tick(Some(&subj), false, late + 130, None);
            let _ = w.tick(Some(&subj), false, after, None);
            let e = w.extension.as_ref().unwrap();
            assert_eq!(
                e.budget_extra_secs(after),
                120 * 60,
                "restart={restart}: the grant lives to New York's midnight"
            );
            // And it rolls at New York's midnight (05:00 BST).
            assert_eq!(e.budget_extra_secs(late + 6 * 3600), 0);
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// The ledgers go with the pairing: a release clears them, another
    /// pairing's are refused on restore, and an install from before they were
    /// bound adopts its own.
    #[test]
    fn ledgers_are_bound_to_the_pairing() {
        let budget = json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1});
        let used = |w: &Warden, t: i64| w.usage.as_ref().unwrap().used_today(t);

        // A release clears them; the next family starts from nothing.
        let (mut w, subj, base, _) = paired("bound-release");
        put(&w, &subj, ClauseKind::Budget, budget.clone());
        let _ = w.tick(Some(&subj), true, NOW, None);
        let _ = w.tick(Some(&subj), true, NOW + 300, None);
        assert_eq!(used(&w, NOW + 300), 300);
        w.apply_release(NOW as u64 + 301);
        assert!(!base.join("usage.json").exists());
        assert!(!base.join("ledger-owner").exists());
        let next = TestGuardian::from_seed(0x77);
        w.set_pairing(&next.pubkey().to_hex(), &subj).unwrap();
        put(&w, &subj, ClauseKind::Budget, budget.clone());
        let _ = w.tick(Some(&subj), true, NOW + 310, None);
        assert_eq!(used(&w, NOW + 310), 0, "nothing carried over");
        let _ = std::fs::remove_dir_all(&base);

        // Another pairing's, left on disk, are refused on restore.
        let (mut w, subj, base, guardian) = paired("bound-mismatch");
        put(&w, &subj, ClauseKind::Budget, budget.clone());
        let _ = w.tick(Some(&subj), true, NOW, None);
        let _ = w.tick(Some(&subj), true, NOW + 300, None);
        drop(w);
        let stranger = TestGuardian::from_seed(0x78).pubkey().to_hex();
        std::fs::write(base.join("ledger-owner"), format!("{stranger} {subj} 0")).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w2.tick(Some(&subj), true, NOW + 310, None);
        assert_eq!(used(&w2, NOW + 310), 0, "refused");
        let owner = std::fs::read_to_string(base.join("ledger-owner")).unwrap();
        assert!(owner.starts_with(&guardian.pubkey().to_hex()));
        let _ = std::fs::remove_dir_all(&base);

        // An upgrade with no owner record adopts its own.
        let (mut w, subj, base, guardian) = paired("bound-upgrade");
        put(&w, &subj, ClauseKind::Budget, budget);
        let _ = w.tick(Some(&subj), true, NOW, None);
        let _ = w.tick(Some(&subj), true, NOW + 300, None);
        drop(w);
        std::fs::remove_file(base.join("ledger-owner")).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w2.tick(Some(&subj), true, NOW + 310, None);
        assert_eq!(used(&w2, NOW + 310), 300, "adopted, not wiped");
        assert!(base.join("ledger-owner").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An install of the live version upgrades with what it wrote: its usage
    /// ledger (no chargeable journal, no owner record) is adopted, and a gift
    /// it applied from the clause slot, with no gift record yet, is not
    /// applied again but retired. A gift record in the first shape this
    /// branch wrote (no retired ids) still loads and lands.
    #[test]
    fn ledgers_and_gifts_written_by_earlier_builds_load() {
        let (mut w, subj, base, guardian) = paired("earlier-builds");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        // The day and week keys as any build writes them for NOW.
        let fresh: serde_json::Value =
            serde_json::from_str(&w.usage.as_ref().unwrap().snapshot()).unwrap();
        drop(w);
        let _ = std::fs::remove_file(base.join("ledger-owner"));
        // The live version's usage ledger: exactly its fields.
        let usage = json!({
            "tz": "Europe/London", "week_start": "mon",
            "day_key": fresh["day_key"], "week_key": fresh["week_key"],
            "used_today_secs": 300, "used_week_secs": 300, "learning_today_secs": 0,
            "unrecognised_today_secs": 0, "out_of_hours_today_secs": 0,
            "out_of_hours_week_secs": 0, "out_of_hours_nights_week": 0,
            "minutes_today": fresh["minutes_today"],
            "bucket_today_secs": {}, "bucket_week_secs": {},
        });
        std::fs::write(base.join("usage.json"), usage.to_string()).unwrap();
        // Its extension ledger, with a slot gift already applied.
        let ext = json!({
            "tz": "Europe/London", "day_key": fresh["day_key"], "applied": ["gift:g1"],
            "schedule_secs": 0, "budget_secs": 600, "schedule_consumed_secs": 0,
            "budget_baseline_today_secs": null, "budget_baseline_week_secs": null,
            "schedule_deduct_secs": 0, "budget_deduct_secs": 0, "bucket_extra": {},
            "time_pools": {}, "time_topup_seq": 0,
        });
        std::fs::write(base.join("extension.json"), ext.to_string()).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let gift = |id: &str, minutes: u16| {
            json!({"v": 1, "issuedAt": NOW as u64 - 60, "id": id, "minutes": minutes,
                   "expiresAt": NOW as u64 + 3 * 3600})
        };
        put(&w2, &subj, ClauseKind::Gift, gift("g1", 10));

        let d = w2.tick(Some(&subj), true, NOW + 10, None);
        assert_eq!(
            w2.usage.as_ref().unwrap().used_today(NOW + 10),
            300,
            "adopted, not wiped"
        );
        assert!(
            !d[0]
                .effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { .. })),
            "the slot gift the live version applied is not applied again"
        );
        assert_eq!(
            w2.extension.as_ref().unwrap().budget_extra_secs(NOW + 10),
            600
        );
        assert!(
            w2.gifts_now(NOW as u64 + 11).is_empty(),
            "and it is retired"
        );
        drop(w2);

        // A gift record in its first shape: a counter and the pending gifts.
        let mut w3 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w3.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let first_shape = json!({"seq": 50, "gifts": {"g2": gift("g2", 15)}});
        w3.child_clauses
            .put_child_clause(
                &subj,
                charter_proto::PENDING_GIFTS_STORE_KEY,
                50,
                &first_shape.to_string(),
            )
            .unwrap();
        let d = w3.tick(Some(&subj), true, NOW + 20, None);
        assert!(
            d[0].effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { minutes: 15 })),
            "{:?}",
            d[0].effects
        );
        assert!(w3.gifts_now(NOW as u64 + 21).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An owner record that will not read is moved aside on its own: the
    /// ledgers that read are kept. Whose they are is then unknown, so the
    /// extra time starts afresh and the usage is kept only to the day's end.
    #[test]
    fn an_unreadable_owner_record_keeps_the_usage_but_not_the_extra_time() {
        let budget = json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1});
        let (mut w, subj, base, guardian) = paired("owner-unreadable");
        put(&w, &subj, ClauseKind::Budget, budget);
        let _ = w.tick(Some(&subj), true, NOW, None);
        assert!(w.extension.as_mut().unwrap().apply(
            NOW + 1,
            &"ab".repeat(32),
            30,
            charter_schedule::Dimension::Budget
        ));
        let _ = w.tick(Some(&subj), true, NOW + 300, None);
        assert!(w.usage.as_ref().unwrap().used_today(NOW + 300) >= 300);
        assert!(w.extension.as_ref().unwrap().budget_extra_secs(NOW + 300) > 0);
        drop(w);
        let bad: &[u8] = &[0xff, 0xfe, 0x00, 0x7b];
        std::fs::write(base.join("ledger-owner"), bad).unwrap();

        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w2.tick(Some(&subj), false, NOW + 400, None);
        assert!(w2.usage_stand_in, "held while the owner will not read");
        let at = NOW + 400 + LEDGER_MOVE_ASIDE_SECS;
        let _ = w2.tick(Some(&subj), false, at, None);
        assert!(!w2.usage_stand_in && !w2.extension_stand_in);
        assert!(
            w2.usage.as_ref().unwrap().used_today(at) >= 300,
            "the readable usage is kept"
        );
        assert_eq!(
            w2.extension.as_ref().unwrap().budget_extra_secs(at),
            0,
            "the extra time is not"
        );
        assert!(base.join("usage.json").exists(), "never moved aside");
        assert!(!base.join(format!("usage.json.unreadable-{at}")).exists());
        assert_eq!(
            std::fs::read(base.join(format!("ledger-owner.unreadable-{at}"))).unwrap(),
            bad
        );
        assert!(base.join("ledger-provisional").exists());
        drop(w2);

        // A restart the same day keeps it; the next day starts afresh.
        let mut w3 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w3.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w3.tick(Some(&subj), false, at + 60, None);
        assert!(w3.usage.as_ref().unwrap().used_today(at + 60) >= 300);
        assert_eq!(w3.extension.as_ref().unwrap().budget_extra_secs(at + 60), 0);
        let tomorrow = NOW + 86_400;
        let _ = w3.tick(Some(&subj), false, tomorrow, None);
        let u = w3.usage.as_ref().unwrap();
        assert_eq!(u.used_today(tomorrow), 0);
        assert_eq!(
            u.used_week(tomorrow),
            0,
            "nothing of an unknown owner's carries on"
        );
        assert!(!base.join("ledger-provisional").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ledger that will not read after a restart no longer leaves the phone
    /// open: the schedule still decides at once, the budget is stood in for by
    /// its own lock after the grace, the emergency unlock outranks that lock,
    /// STATUS says so, and after ten minutes the file is moved aside (never
    /// written over) and a fresh ledger lifts the lock.
    #[test]
    fn an_unreadable_ledger_after_a_restart_locks_after_the_grace() {
        let (mut w, subj, base, guardian) = paired("ledger-unreadable-lock");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        let _ = w.tick(Some(&subj), true, NOW + 60, None);
        drop(w);
        let usage = base.join("usage.json");
        let bad: &[u8] = &[0xff, 0xfe, 0x00, 0x7b];
        std::fs::write(&usage, bad).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let d = w2.tick(Some(&subj), true, NOW + 100, None);
        assert!(!d[0].locked, "inside the grace");
        let status = w2.build_status(NOW as u64 + 100).expect("status");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert_eq!(v["ledgerUnreadable"], json!(true));
        let d = w2.tick(Some(&subj), true, NOW + 100 + LEDGER_GRACE_SECS, None);
        assert!(d[0].locked, "the lock stands in for the budget");
        assert_eq!(d[0].reason, LEDGER_UNREADABLE_REASON);
        assert!(d[0].configured);
        // The emergency unlock outranks it.
        let _ = w2.break_glass((NOW + 100 + LEDGER_GRACE_SECS) as u64);
        let d = w2.tick(Some(&subj), true, NOW + 110 + LEDGER_GRACE_SECS, None);
        assert!(
            !d[0].locked,
            "the emergency unlock outranks the stand-in lock"
        );
        assert_eq!(std::fs::read(&usage).unwrap(), bad, "never overwritten");
        let _ = std::fs::remove_dir_all(&base);

        // Ten minutes on: moved aside, fresh ledger, lock lifted.
        let (mut w, subj, base, guardian) = paired("ledger-unreadable-aside");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        drop(w);
        let usage = base.join("usage.json");
        std::fs::write(&usage, bad).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w2.tick(Some(&subj), true, NOW + 100, None);
        let d = w2.tick(Some(&subj), true, NOW + 300, None);
        assert_eq!(d[0].reason, LEDGER_UNREADABLE_REASON);
        let at = NOW + 100 + LEDGER_MOVE_ASIDE_SECS;
        let d = w2.tick(Some(&subj), true, at, None);
        assert!(!d[0].locked, "a fresh ledger lifts it");
        assert!(!w2.usage_stand_in);
        let aside = base.join(format!("usage.json.unreadable-{at}"));
        assert_eq!(std::fs::read(&aside).unwrap(), bad, "kept, not overwritten");
        assert_eq!(
            w2.build_status(at as u64)
                .expect("status")
                .ledger_unreadable,
            None
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ward with only a schedule does not lock for an unreadable ledger: the
    /// schedule decides on its own, inside its window and out.
    #[test]
    fn an_unreadable_ledger_leaves_a_schedule_only_ward_to_its_schedule() {
        let (mut w, subj, base, guardian) = paired("ledger-unreadable-sched");
        put(
            &w,
            &subj,
            ClauseKind::Schedule,
            json!({
                "v": 1,
                "tz": "Europe/London",
                "weekly": { "mon": [{ "start": "16:00", "end": "20:00" }] },
                "issuedAt": 1
            }),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        drop(w);
        std::fs::write(base.join("usage.json"), [0xff, 0xfe]).unwrap();
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        let _ = w2.tick(Some(&subj), true, NOW + 10, None);
        let d = w2.tick(Some(&subj), true, NOW + 10 + LEDGER_GRACE_SECS, None);
        assert!(!d[0].locked, "inside the window, as ever");
        assert!(d[0].configured);
        // Past the window the schedule locks on its own.
        let d = w2.tick(Some(&subj), true, NOW + 3 * 3600, None);
        assert!(d[0].locked);
        assert_eq!(d[0].reason, "schedule");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A stand-down alone does not latch `ever_configured`, on purpose. So a
    /// store that stopped reading under that lock reported locked but not
    /// configured, and Kotlin cleared the baseline: a store fault opened the
    /// install lock, and every other restriction, on a phone still locked.
    #[test]
    fn an_unreadable_store_under_a_stand_down_lock_stays_configured() {
        let (mut w, subj, base, _) = paired("standdown-unreadable");
        put(
            &w,
            &subj,
            ClauseKind::StandDown,
            json!({
                "v": 1,
                "issuedAt": NOW,
                "id": "sd-unreadable",
                "expiresAt": NOW + 4 * 3600,
                "graceSecs": 60,
            }),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        let d = w.tick(Some(&subj), true, NOW + 61, None);
        assert!(d[0].locked, "the stand-down lock has landed");
        assert!(
            !w.ever_configured,
            "a stand-down alone still does not latch"
        );

        make_unreadable(&base, &subj, ClauseKind::StandDown);
        let d = w.tick(Some(&subj), true, NOW + 62, None);
        assert!(d[0].locked, "the lock is held through the fault");
        assert_eq!(d[0].reason, "hold");
        assert!(
            d[0].configured,
            "a held lock must not clear the baseline underneath it"
        );
        assert!(!w.ever_configured, "and holding it latches nothing");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// I17 still stands: a store fault on a ward who was never configured and
    /// is not locked must not start restricting the phone.
    #[test]
    fn an_unreadable_store_on_an_unlocked_unconfigured_ward_stays_unconfigured() {
        let (mut w, subj, base, _) = paired("unconfigured-unreadable");
        make_unreadable(&base, &subj, ClauseKind::StandDown);
        let d = w.tick(Some(&subj), true, NOW, None);
        assert!(!d[0].locked);
        assert!(!d[0].configured, "nothing to enforce: I17");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Any enforceable clause is a charter: a ward with only blocked apps, web
    /// rules, saved networks or a hotspot rule gets the baseline too. Gift,
    /// update and lifeline do not count.
    #[test]
    fn any_enforceable_clause_configures_the_ward() {
        let cases = [
            (
                ClauseKind::Apps,
                json!({"v": 1, "issuedAt": 1, "posture": "blocklist", "blocked": ["app.example.game"]}),
            ),
            (ClauseKind::Content, json!({"v": 1, "issuedAt": 1})),
            (ClauseKind::Connections, json!({"v": 1, "issuedAt": 1})),
            (ClauseKind::Tethering, json!({"v": 1, "issuedAt": 1})),
            (ClauseKind::AppRules, json!({"v": 1, "issuedAt": 1})),
            (ClauseKind::Times, json!({"v": 1, "issuedAt": 1})),
        ];
        for (kind, body) in cases {
            let (mut w, subj, base, _) = paired(&format!("configured-{kind:?}"));
            put(&w, &subj, kind, body);
            let d = w.tick(Some(&subj), true, NOW, None);
            assert!(d[0].configured, "{kind:?} alone is a charter");
            assert!(!d[0].locked, "{kind:?} alone locks nothing");
            assert!(w.ever_configured, "{kind:?} latches");
            let _ = std::fs::remove_dir_all(&base);
        }
        let not_charters = [
            (
                ClauseKind::Lifeline,
                json!({"v": 1, "issuedAt": 1, "numbers": []}),
            ),
            (ClauseKind::Gift, json!({"v": 1, "issuedAt": 1})),
            (ClauseKind::Update, json!({"v": 1, "issuedAt": 1})),
        ];
        for (kind, body) in not_charters {
            let (mut w, subj, base, _) = paired(&format!("not-configured-{kind:?}"));
            put(&w, &subj, kind, body);
            let d = w.tick(Some(&subj), true, NOW, None);
            assert!(!d[0].configured, "{kind:?} alone is not a charter");
            assert!(!w.ever_configured);
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// Usage access switched off: every lit second is charged to the budget
    /// at once, and after two minutes the lock stands in for the blind meter.
    /// Break-glass still outranks it, and access coming back lifts it.
    #[test]
    fn usage_access_off_charges_the_budget_then_locks_a_metered_ward() {
        let (mut w, subj, base, _) = paired("usage-access-off");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        assert!(!w.tick(Some(&subj), true, NOW, Some("app.example.game"))[0].locked);
        w.set_usage_access(false);
        // No foreground (it cannot be read), screen on: charged regardless.
        let d = w.tick(None, true, NOW + 60, None);
        assert!(!d[0].locked, "inside the grace");
        assert_eq!(w.usage.as_ref().unwrap().used_today(NOW + 60), 60);
        let d = w.tick(None, true, NOW + 179, None);
        assert!(
            !d[0].locked,
            "the grace runs from the first tick that saw it off"
        );
        let d = w.tick(None, true, NOW + 181, None);
        assert!(d[0].locked, "the lock stands in for the blind meter");
        assert_eq!(d[0].reason, USAGE_ACCESS_REASON);
        // The stand-in lock charges nothing.
        let used = w.usage.as_ref().unwrap().used_today(NOW + 181);
        let d = w.tick(None, true, NOW + 241, None);
        assert!(d[0].locked);
        assert_eq!(w.usage.as_ref().unwrap().used_today(NOW + 241), used);
        // The emergency unlock outranks it.
        let bg: serde_json::Value = serde_json::from_str(&w.break_glass(NOW as u64 + 250)).unwrap();
        assert_eq!(bg["allowed"], json!(true));
        let d = w.tick(None, true, NOW + 260, None);
        assert!(!d[0].locked);
        assert_eq!(d[0].reason, "breakglass");
        // Access back: no stand-in lock.
        w.set_usage_access(true);
        let d = w.tick(Some(&subj), true, NOW + 2_000, Some("app.example.game"));
        assert!(!d[0].locked);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The grace is one per day: switching access on for a tick does not
    /// restart it, nor does a restart.
    #[test]
    fn the_usage_access_grace_is_spent_once_a_day() {
        let (mut w, subj, base, guardian) = paired("usage-access-cumulative");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 600, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        // Off for 100 s, on for a tick, off again.
        w.set_usage_access(false);
        let _ = w.tick(None, true, NOW + 10, None);
        let _ = w.tick(None, true, NOW + 110, None);
        w.set_usage_access(true);
        let _ = w.tick(Some(&subj), true, NOW + 112, None);
        w.set_usage_access(false);
        let _ = w.tick(None, true, NOW + 114, None);
        let d = w.tick(None, true, NOW + 125, None);
        assert!(!d[0].locked, "111 s spent");
        let d = w.tick(None, true, NOW + 135, None);
        assert_eq!(
            d[0].reason, USAGE_ACCESS_REASON,
            "the rest of the grace, not a new one"
        );
        // A restart keeps what was spent.
        drop(w);
        let mut w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w2.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        w2.set_usage_access(false);
        let _ = w2.tick(None, true, NOW + 140, None);
        let d = w2.tick(None, true, NOW + 142, None);
        assert_eq!(
            d[0].reason, USAGE_ACCESS_REASON,
            "still spent after a restart"
        );
        // A new day brings a new grace.
        let next_day = NOW + 24 * 3600;
        let _ = w2.tick(None, true, next_day, None);
        let d = w2.tick(None, true, next_day + 60, None);
        assert!(!d[0].locked, "a fresh day's grace");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ward with nothing metered has no meter to stand in for.
    #[test]
    fn usage_access_off_does_not_lock_an_unmetered_ward() {
        let (mut w, subj, base, _) = paired("usage-access-unmetered");
        put(
            &w,
            &subj,
            ClauseKind::Apps,
            json!({"v": 1, "issuedAt": 1, "posture": "blocklist", "blocked": ["app.example.game"]}),
        );
        w.set_usage_access(false);
        for t in [0, 60, 300, 900] {
            assert!(!w.tick(None, true, NOW + t, None)[0].locked);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// STATUS says so while it lasts, and only then.
    #[test]
    fn status_carries_usage_access_off_only_while_it_is() {
        let (mut w, subj, base, _) = paired("usage-access-status");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120, "issuedAt": 1}),
        );
        let _ = w.tick(Some(&subj), true, NOW, None);
        w.usage_access_off = true;
        let status = w.build_status(NOW as u64).expect("status");
        let on: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert_eq!(on["usageAccessOff"], json!(true));
        assert!(on.get("unreadableClauses").is_none());
        w.usage_access_off = false;
        let status = w.build_status(NOW as u64).expect("status");
        let off: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert!(off.get("usageAccessOff").is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A Home app a rule names that the phone cannot suspend is named in
    /// STATUS while it lasts, and only then.
    #[test]
    fn status_names_an_app_it_cannot_suspend() {
        let (mut w, subj, base, _) = paired("unenforceable-status");
        let _ = w.tick(Some(&subj), true, NOW, None);
        w.set_unenforceable_apps(r#"["com.example.home", " ", "com.example.home"]"#);
        let status = w.build_status(NOW as u64).expect("status");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert_eq!(v["unenforceableApps"], json!(["com.example.home"]));
        w.set_unenforceable_apps("[]");
        let plain = w.build_status(NOW as u64).expect("status");
        assert_eq!(plain.unenforceable_apps, None);
        assert_eq!(plain.usage_access_off, None);
        assert_eq!(plain.unreadable_clauses, None);
        assert_eq!(plain.ledger_unreadable, None);
        w.set_unenforceable_apps("not json");
        assert_eq!(w.build_status(NOW as u64).unwrap().unenforceable_apps, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The latch survives a restart, so a store fault after a reboot still
    /// keeps the baseline up; a release clears it.
    #[test]
    fn the_configured_latch_is_persisted_and_cleared_by_a_release() {
        let (mut w, subj, base, guardian) = paired("latch-persisted");
        put(
            &w,
            &subj,
            ClauseKind::Apps,
            json!({"v": 1, "issuedAt": 1, "posture": "blocklist", "blocked": ["app.example.game"]}),
        );
        assert!(w.tick(Some(&subj), true, NOW, None)[0].configured);
        drop(w);
        let w2 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert!(w2.ever_configured, "a restart keeps the latch");
        drop(w2);
        let mut w3 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w3.set_pairing(&guardian.pubkey().to_hex(), &subj).unwrap();
        w3.apply_release(NOW as u64);
        assert!(!w3.ever_configured);
        drop(w3);
        let w4 = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        assert!(!w4.ever_configured, "a release clears it for good");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// F1: each per-app enforcement input answers `Err` for an unreadable
    /// clause, never the empty answer that told Kotlin to lift every block.
    #[test]
    fn an_unreadable_per_app_clause_is_an_error_not_an_empty_policy() {
        let (mut w, subj, base, _) = paired("f1-unreadable");
        put(
            &w,
            &subj,
            ClauseKind::Apps,
            json!({"v": 1, "posture": "blocklist", "blocked": ["app.example.block"], "issuedAt": 1}),
        );
        put(
            &w,
            &subj,
            ClauseKind::AppRules,
            json!({"v": 1, "tz": "Europe/London", "rules": [], "issuedAt": 1}),
        );
        put(
            &w,
            &subj,
            ClauseKind::Buckets,
            json!({"v": 1, "tz": "Europe/London", "buckets": [
                {"id": "play", "label": "Play", "apps": ["app.example.game"], "dailyMinutes": 30}
            ], "issuedAt": 1}),
        );
        // Seed the usage ledger so the bucket read is really consulted.
        let _ = w.tick(Some(&subj), true, NOW, None);
        assert!(w.app_policy(NOW).unwrap().contains("app.example.block"));
        assert!(w.app_rule_suspensions(NOW).is_ok());
        assert!(w.bucket_suspensions(NOW).is_ok());

        for kind in [ClauseKind::Apps, ClauseKind::AppRules, ClauseKind::Buckets] {
            make_unreadable(&base, &subj, kind);
        }
        let e = w.app_policy(NOW).expect_err("unreadable apps clause");
        assert!(e.contains("unreadable"), "{e}");
        assert!(w.app_rule_suspensions(NOW).is_err());
        assert!(w.bucket_suspensions(NOW).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The debugging answer distinguishes a store that will not READ (hold:
    /// Kotlin writes nothing, so a transient EIO cannot turn adb off for
    /// good) from a clause that is absent or malformed (blocked).
    #[test]
    fn an_unreadable_debugging_clause_holds_and_a_bad_one_blocks() {
        use crate::{DEBUGGING_BLOCKED, DEBUGGING_HOLD};
        let (w, subj, base, _) = paired("debugging-hold");
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED, "absent");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": true}),
        );
        assert_eq!(w.debugging_until(NOW), 0);

        make_unreadable(&base, &subj, ClauseKind::Debugging);
        assert_eq!(w.debugging_until(NOW), DEBUGGING_HOLD, "unreadable");

        let _ = std::fs::remove_dir_all(
            base.join("children")
                .join(&subj)
                .join("clauses")
                .join(format!("{}.json", ClauseKind::Debugging.store_key())),
        );
        assert!(w
            .child_clauses
            .put_child_clause(
                &subj,
                ClauseKind::Debugging.store_key(),
                2,
                &json!({"v": 1, "issuedAt": 2, "allow": "yes"}).to_string(),
            )
            .unwrap());
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED, "malformed");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Overwrite the stored debugging clause file with raw bytes, so the
    /// store READS it but cannot parse it.
    fn corrupt_clause_file(base: &Path, subj: &str, bytes: &[u8]) {
        let file = base
            .join("children")
            .join(subj)
            .join("clauses")
            .join(format!("{}.json", ClauseKind::Debugging.store_key()));
        std::fs::write(file, bytes).unwrap();
    }

    /// A stored clause that will not parse is MALFORMED (blocked), not
    /// unreadable (hold): otherwise a corrupt `16.json` would hold on every
    /// tick for ever and a timed window would never close. Pins the wording
    /// `clause_error_is_malformed` relies on.
    #[test]
    fn a_corrupt_debugging_clause_file_is_blocked_not_held() {
        use crate::DEBUGGING_BLOCKED;
        let (w, subj, base, _) = paired("debugging-corrupt");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": true, "until": NOW + 3_600}),
        );
        assert_eq!(w.debugging_until(NOW), NOW + 3_600);

        for bytes in [&b"{not json"[..], b"", b"\xff\xfe\x00 not utf-8"] {
            corrupt_clause_file(&base, &subj, bytes);
            for _ in 0..(MAX_DEBUGGING_HOLDS + 2) {
                assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED, "{bytes:?}");
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An I/O error holds for at most MAX_DEBUGGING_HOLDS reads in a row; the
    /// next one blocks, and it stays blocked even once reads would fail the
    /// same way again.
    #[test]
    fn an_unreadable_debugging_clause_holds_three_times_then_blocks() {
        use crate::{DEBUGGING_BLOCKED, DEBUGGING_HOLD};
        let (w, subj, base, _) = paired("debugging-hold-3");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": true}),
        );
        assert_eq!(w.debugging_until(NOW), 0);
        make_unreadable(&base, &subj, ClauseKind::Debugging);
        for n in 1..=MAX_DEBUGGING_HOLDS {
            assert_eq!(w.debugging_until(NOW), DEBUGGING_HOLD, "hold {n}");
        }
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED, "4th in a row");
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED, "stays blocked");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// With no answer yet (first read since process start) only the count rule
    /// applies.
    #[test]
    fn an_unreadable_debugging_clause_with_no_prior_answer_uses_the_count_rule() {
        use crate::{DEBUGGING_BLOCKED, DEBUGGING_HOLD};
        let (w, subj, base, _) = paired("debugging-hold-first");
        make_unreadable(&base, &subj, ClauseKind::Debugging);
        for _ in 0..MAX_DEBUGGING_HOLDS {
            assert_eq!(w.debugging_until(NOW), DEBUGGING_HOLD);
        }
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An I/O error never overrides a blocked answer: a store that fails
    /// after a BLOCKED read stays blocked from the first error.
    #[test]
    fn an_unreadable_debugging_clause_after_a_blocked_answer_is_blocked() {
        use crate::DEBUGGING_BLOCKED;
        let (w, subj, base, _) = paired("debugging-hold-after-blocked");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": false}),
        );
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED);
        make_unreadable(&base, &subj, ClauseKind::Debugging);
        assert_eq!(w.debugging_until(NOW), DEBUGGING_BLOCKED);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An I/O error after an `until` that has passed is blocked (the window
    /// closes even if the store cannot be read); before it, the window holds.
    #[test]
    fn an_unreadable_debugging_clause_after_an_expired_until_is_blocked() {
        use crate::{DEBUGGING_BLOCKED, DEBUGGING_HOLD};
        let (w, subj, base, _) = paired("debugging-hold-expired");
        let until = NOW + 100;
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": true, "until": until}),
        );
        assert_eq!(w.debugging_until(NOW), until);
        make_unreadable(&base, &subj, ClauseKind::Debugging);
        assert_eq!(w.debugging_until(until - 1), DEBUGGING_HOLD, "still open");
        assert_eq!(w.debugging_until(until), DEBUGGING_BLOCKED, "ends AT until");
        assert_eq!(w.debugging_until(until - 1), DEBUGGING_BLOCKED, "sticky");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A successful read resets the hold count (and records the new answer).
    #[test]
    fn a_successful_debugging_read_resets_the_hold_count() {
        use crate::DEBUGGING_HOLD;
        let (w, subj, base, _) = paired("debugging-hold-reset");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 1, "allow": true}),
        );
        for round in 0..3 {
            assert_eq!(w.debugging_until(NOW), 0, "round {round}");
            make_unreadable(&base, &subj, ClauseKind::Debugging);
            for n in 1..=MAX_DEBUGGING_HOLDS {
                assert_eq!(w.debugging_until(NOW), DEBUGGING_HOLD, "{round}/{n}");
            }
            // Heal the store: remove the directory and rewrite the clause.
            std::fs::remove_dir_all(
                base.join("children")
                    .join(&subj)
                    .join("clauses")
                    .join(format!("{}.json", ClauseKind::Debugging.store_key())),
            )
            .unwrap();
            put(
                &w,
                &subj,
                ClauseKind::Debugging,
                json!({"v": 1, "issuedAt": 2 + round, "allow": true}),
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The pairing floor: a debugging clause issued before the CURRENT
    /// pairing (a re-paired device refetching its old `allow: true`) is
    /// blocked; one issued after it is honoured.
    #[test]
    fn a_debugging_clause_from_before_the_pairing_is_blocked() {
        let (mut w, subj, base, _) = paired("debugging-floor");
        put(
            &w,
            &subj,
            ClauseKind::Debugging,
            json!({"v": 1, "issuedAt": 50, "allow": true}),
        );
        // The test pairing path leaves paired_at at 0 (legacy): honoured.
        assert_eq!(w.debugging_until(NOW), 0);

        w.paired_at = 100;
        assert_eq!(w.debugging_until(NOW), crate::DEBUGGING_BLOCKED);

        assert!(w
            .child_clauses
            .put_child_clause(
                &subj,
                ClauseKind::Debugging.store_key(),
                200,
                &json!({"v": 1, "issuedAt": 200, "allow": true}).to_string(),
            )
            .unwrap());
        assert_eq!(w.debugging_until(NOW), 0, "issued after the pairing");

        // Exactly at the floor is the current pairing's, not an earlier one's.
        w.paired_at = 200;
        assert_eq!(w.debugging_until(NOW), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// F2 / N1: a pairing record that will not READ at init reports the device
    /// as paired (so Kotlin keeps the install lock up), the tick HOLDS rather
    /// than emitting the release, every per-app and web read is an error
    /// rather than "none", a fresh pin is refused, and the next poll picks the
    /// record back up once it reads.
    #[test]
    fn an_unreadable_pairing_holds_the_device_paired_and_heals_on_poll() {
        let (w, _subj, base, guardian) = paired("f2-unreadable");
        drop(w);
        let file = base.join("pairing.json");
        let saved = base.join("pairing.json.saved");
        std::fs::rename(&file, &saved).unwrap();
        std::fs::create_dir(&file).unwrap();

        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20)
            .expect("an unreadable pairing never fails init");
        let init = w.init_result();
        assert!(init.paired, "unreadable is NOT unpaired");
        assert!(init.pairing_unreadable);
        let state = w.pairing_state();
        assert!(state.paired && state.pairing_unreadable);
        assert!(state.guardian.is_none(), "no guardian is invented");

        // N1: the tick must not release — no `subject: None, locked: false`.
        let d = w.tick(None, true, NOW, None);
        assert!(
            !d.iter().any(|d| d.subject.is_none() && !d.locked),
            "an unreadable pairing released the device"
        );
        assert!(d.is_empty(), "a hold re-asserts nothing and lifts nothing");
        assert!(w.app_policy(NOW).is_err());
        assert!(w.app_rule_suspensions(NOW).is_err());
        assert!(w.bucket_suspensions(NOW).is_err());
        assert!(w.require_readable_pairing().is_err());

        // Nothing may be pinned over the top of a record we cannot read.
        let intruder = TestGuardian::from_seed(0x77);
        assert!(w
            .set_pairing(&intruder.pubkey().to_hex(), &intruder.pubkey().to_hex())
            .is_err());
        assert!(w.pair("bunker://00?relay=wss://relay.example", 1).is_err());

        // Still unreadable: a poll leaves it held, not released.
        let lock = Mutex::new(Some(w));
        let _ = poll_once_locked(&lock, NOW as u64);
        {
            let g = lock.lock().unwrap();
            let w = g.as_ref().unwrap();
            assert!(w.pairing_state().paired && w.pairing_state().pairing_unreadable);
        }

        // Readable again: the next poll takes the real pairing straight back.
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&saved, &file).unwrap();
        let _ = poll_once_locked(&lock, NOW as u64 + 15);
        let g = lock.lock().unwrap();
        let w = g.as_ref().unwrap();
        let state = w.pairing_state();
        assert!(state.paired && !state.pairing_unreadable);
        assert_eq!(state.guardian, Some(guardian.pubkey().to_hex()));
        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// N3: a pairing record that reads but will not parse is unreadable, not
    /// unpaired. Only an absent record is unpaired.
    #[test]
    fn a_pairing_that_will_not_parse_is_unreadable_not_unpaired() {
        let (w, _subj, base, _) = paired("n3-garbled");
        drop(w);
        for body in ["{not json", "{}", r#"{"guardian":"zz"}"#] {
            std::fs::write(base.join("pairing.json"), body).unwrap();
            let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
            let state = w.pairing_state();
            assert!(state.paired && state.pairing_unreadable, "{body}");
            assert!(w.tick(None, true, NOW, None).is_empty(), "{body}: held");
        }
        std::fs::remove_file(base.join("pairing.json")).unwrap();
        let w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let state = w.pairing_state();
        assert!(
            !state.paired && !state.pairing_unreadable,
            "absent is unpaired"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- unknown clause versions -----------------------------------------

    /// Every kind this crate parses itself takes its fail-safe on a `v` it
    /// does not implement: the loosening kinds (gift, maintenance, listening,
    /// always-available, update) grant nothing; the lifeline renders no
    /// numbers and keeps the break-glass safety net, exactly as a body that
    /// will not parse does — even when the unknown body says `enabled:false`.
    #[test]
    fn unknown_versions_take_each_kinds_fail_safe() {
        let (mut w, subj, base, _) = paired("versions");
        let now = NOW as u64;

        // v1 controls first, so the v2 answers below are the guard, not a
        // malformed fixture.
        let gift = |v: u32| json!({"v": v, "issuedAt": now - 60, "id": "g1", "minutes": 30, "expiresAt": now + 3600});
        put(&w, &subj, ClauseKind::Gift, gift(1));
        assert!(!w.gifts_now(now).is_empty());
        let maint = |v: u32| json!({"v": v, "untilUnix": now + 600, "issuedAt": 1});
        put(&w, &subj, ClauseKind::Maintenance, maint(1));
        assert!(w.maintenance_open(now));
        assert!(w.maintenance_body().is_some());
        let listening = |v: u32| json!({"v": v, "issuedAt": 1, "mode": "continue", "apps": ["app.example.audio"]});
        put(&w, &subj, ClauseKind::Listening, listening(1));
        assert!(w
            .listening_view(now, true, true)
            .contains("app.example.audio"));
        let always = |v: u32| json!({"v": v, "issuedAt": 1, "apps": [{"pkg": "app.example.book"}]});
        put(&w, &subj, ClauseKind::AlwaysAvailable, always(1));
        assert!(w
            .always_available_view(now, true, "schedule")
            .contains("app.example.book"));
        let lifeline = |v: u32| {
            json!({"v": v, "issuedAt": 1,
                   "numbers": [{"label": "Mum", "number": "07700900123"}],
                   "breakGlass": {"enabled": false, "scope": "full", "durationMinutes": 30}})
        };
        put(&w, &subj, ClauseKind::Lifeline, lifeline(1));
        let view: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(view["numbers"].as_array().unwrap().len(), 1);
        assert!(
            w.break_glass_cfg().is_none(),
            "v1 enabled:false is honoured"
        );

        // Now the same bodies at v2 (the store's floor needs a newer issuedAt).
        let put2 = |w: &Warden, kind: ClauseKind, body: serde_json::Value| {
            assert!(w
                .child_clauses
                .put_child_clause(&subj, kind.store_key(), 2, &body.to_string())
                .unwrap());
        };
        put2(&w, ClauseKind::Gift, gift(2));
        assert!(w.gifts_now(now).is_empty(), "unknown-v gift gives nothing");
        put2(&w, ClauseKind::Maintenance, maint(2));
        assert!(!w.maintenance_open(now), "unknown-v window is shut");
        assert!(w.maintenance_body().is_none(), "and quotes no expiry");
        put2(&w, ClauseKind::Listening, listening(2));
        assert!(!w
            .listening_view(now, true, true)
            .contains("app.example.audio"));
        put2(&w, ClauseKind::AlwaysAvailable, always(2));
        assert!(!w
            .always_available_view(now, true, "schedule")
            .contains("app.example.book"));
        put2(&w, ClauseKind::Lifeline, lifeline(2));
        let view: serde_json::Value = serde_json::from_str(&w.lifeline()).unwrap();
        assert_eq!(
            view["numbers"],
            json!([]),
            "no numbers from an unknown body"
        );
        assert_eq!(view["breakGlass"]["enabled"], true, "safety net stays up");
        assert!(w.break_glass_cfg().is_some());

        // update: an unknown version installs nothing.
        let sha = "a".repeat(64);
        put2(
            &w,
            ClauseKind::Update,
            json!({"v": 2, "packageName": "org.forgesworn.charter", "versionCode": 99,
                   "versionName": "9.9", "url": "https://example.org/k.apk",
                   "apkSha256": sha, "signerCertSha256": sha}),
        );
        w.check_self_update(now);
        assert!(w.drain_installs(now).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- G-7 --------------------------------------------------------------

    #[test]
    fn a_rate_limited_ask_reaches_kotlin_typed_and_readable() {
        let e = SubmitError::from_broker(charter_spine::BrokerError::RateLimited(
            "you've asked a lot recently — try again in a while".into(),
        ));
        assert_eq!(e.code, SubmitError::RATE_LIMITED);
        let v: serde_json::Value = serde_json::from_str(&e.to_json()).unwrap();
        assert_eq!(v["code"], "rate-limited");
        assert_eq!(
            v["error"], "you've asked a lot recently — try again in a while",
            "verbatim, never a Debug string"
        );
        assert!(!v["error"].as_str().unwrap().contains("RateLimited"));

        // An unpaired warden refuses with its own code.
        let (w, _, base, _) = paired("g7");
        let e = w
            .submit_request("time.extend", "{}")
            .expect_err("no broker");
        assert_eq!(e.code, SubmitError::NOT_PAIRED);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- G-8 --------------------------------------------------------------

    /// A paused budget enforces zero, so the lock copy must not quote the
    /// body's raw cap ("up to 2h a day") at the ward.
    #[test]
    fn the_lock_copy_shows_the_enforced_cap_not_the_raw_one() {
        let (mut w, subj, base, _) = paired("g8");
        put(
            &w,
            &subj,
            ClauseKind::Budget,
            json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 120,
                   "paused": true, "issuedAt": 1}),
        );
        let d = w.tick(Some(&subj), true, NOW, None);
        assert!(d[0].locked);
        let line = w.lock_info(NOW).used_line;
        assert!(!line.contains("2h"), "raw cap leaked: {line:?}");
        assert!(line.contains("no screen time today"), "got {line:?}");

        let b = |v: serde_json::Value| serde_json::from_value::<GrantBudget>(v).unwrap();
        let base_b = json!({"v":1,"tz":"UTC","dailyMinutes":120,"issuedAt":1});
        assert_eq!(effective_daily_cap_secs(&b(base_b.clone())), Some(7200));
        let mut v2 = base_b.clone();
        v2["v"] = json!(2);
        assert_eq!(effective_daily_cap_secs(&b(v2)), Some(0));
        let mut revoked = base_b.clone();
        revoked["revoked"] = json!(true);
        revoked["paused"] = json!(true);
        assert_eq!(effective_daily_cap_secs(&b(revoked)), None, "core order");
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- STATUS -----------------------------------------------------------

    /// A relay that is never there: every query unreachable, every publish
    /// refused.
    #[derive(Clone)]
    struct DeadRelay;

    #[async_trait::async_trait]
    impl charter_sys::relay::RelayTransport for DeadRelay {
        async fn publish(
            &self,
            relays: &[charter_sys::relay::RelayUrl],
            _ev: NostrEvent,
        ) -> Vec<(
            charter_sys::relay::RelayUrl,
            charter_sys::relay::PublishOutcome,
        )> {
            relays
                .iter()
                .map(|r| {
                    (
                        r.clone(),
                        charter_sys::relay::PublishOutcome::Failed("down".into()),
                    )
                })
                .collect()
        }
        async fn query(
            &self,
            _relays: &[charter_sys::relay::RelayUrl],
            _filter: charter_sys::relay::Filter,
        ) -> Result<Vec<NostrEvent>, charter_sys::relay::RelayIoError> {
            Err(charter_sys::relay::RelayIoError::Unreachable(
                "no route".into(),
            ))
        }
    }

    fn relay_paired(tag: &str) -> (Warden, PathBuf) {
        let base = temp_base(tag);
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, NOW as u64 - 100).unwrap();
        (w, base)
    }

    /// Unreachable broker rounds are counted (consecutively) onto STATUS
    /// `relayUnreachablePolls`, and a round that reaches a relay resets it.
    #[test]
    fn unreachable_polls_are_counted_onto_status_and_reset() {
        let (mut w, base) = relay_paired("unreachable");
        let sk = *w.machine_sk.clone().unwrap();
        let guardian = w.guardian.unwrap();
        let relays = w.relays.clone();
        w.relay = Some(std::sync::Arc::new(
            crate::relay::BlockingRelay::new(DeadRelay, sk, guardian, relays).unwrap(),
        ));
        w.broker = Some(w.build_broker(Box::new(DeadRelay)).unwrap());
        assert_eq!(
            w.build_status(NOW as u64).unwrap().relay_unreachable_polls,
            None
        );
        let lock = Mutex::new(Some(w));

        let r = poll_once_locked(&lock, NOW as u64);
        assert!(r.polled && !r.status_emitted);
        let polls = |lock: &Mutex<Option<Warden>>, at: u64| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .build_status(at)
                .unwrap()
                .relay_unreachable_polls
        };
        assert_eq!(polls(&lock, NOW as u64), Some(1));
        let _ = poll_once_locked(&lock, NOW as u64 + 15);
        assert_eq!(polls(&lock, NOW as u64 + 15), Some(2));

        // The network comes back.
        {
            let mut g = lock.lock().unwrap();
            let w = g.as_mut().unwrap();
            w.wire_test_relay(charter_sys::relay::MockRelayTransport::new())
                .unwrap();
        }
        let r = poll_once_locked(&lock, NOW as u64 + 30);
        assert!(r.status_emitted);
        assert_eq!(
            polls(&lock, NOW as u64 + 30),
            None,
            "reset by a reached round"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `appVersionName` rides STATUS; `clockSteppedBackFrom` is stamped on
    /// the one status after a backwards step, and a stamp whose status did
    /// not reach a relay is carried.
    #[test]
    fn status_carries_version_name_and_the_clock_step() {
        let (mut w, base) = relay_paired("clockstep");
        w.set_app_version_name("0.6.12");
        w.set_app_version_name("  "); // blank never clears a known name
        let mock = charter_sys::relay::MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));
        let last = |lock: &Mutex<Option<Warden>>| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_status_for_tests()
                .cloned()
                .unwrap()
        };

        let t = NOW as u64;
        assert!(poll_once_locked(&lock, t).status_emitted);
        let s = last(&lock);
        assert_eq!(s.app_version_name.as_deref(), Some("0.6.12"));
        assert_eq!(s.clock_stepped_back_from, None);

        // The clock steps back an hour: emitted at once, stamped with where from.
        assert!(poll_once_locked(&lock, t - 3600).status_emitted);
        assert_eq!(last(&lock).clock_stepped_back_from, Some(t));

        // A heartbeat later: no step, no stamp.
        assert!(poll_once_locked(&lock, t - 3600 + 61).status_emitted);
        assert_eq!(last(&lock).clock_stepped_back_from, None);

        // A step whose status reaches no relay is carried for the retry.
        let _ = mock.clone().with_failing_relay("wss://relay.example");
        let r = poll_once_locked(&lock, t - 7200);
        assert!(!r.status_emitted);
        let g = lock.lock().unwrap();
        assert_eq!(
            g.as_ref().unwrap().status_step_undelivered,
            Some(t - 3600 + 61)
        );
        drop(g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `debuggingOpen` rides STATUS exactly as Kotlin read it back from the
    /// platform (absent while unknown), and a change goes out at once rather
    /// than waiting for the heartbeat: the guardian has just flipped it.
    #[test]
    fn status_carries_debugging_open_and_emits_on_its_change() {
        let (mut w, base) = relay_paired("debugging-open");
        let mock = charter_sys::relay::MockRelayTransport::new();
        w.wire_test_relay(mock).unwrap();
        let lock = Mutex::new(Some(w));
        let set = |lock: &Mutex<Option<Warden>>, open: Option<bool>| {
            lock.lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .set_debugging_open(open);
        };
        let last = |lock: &Mutex<Option<Warden>>| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_status_for_tests()
                .cloned()
                .unwrap()
        };

        let t = NOW as u64;
        assert!(poll_once_locked(&lock, t).status_emitted);
        assert_eq!(last(&lock).debugging_open, None, "unknown ⇒ absent");

        set(&lock, Some(false));
        assert!(
            poll_once_locked(&lock, t + 1).status_emitted,
            "change ⇒ emit"
        );
        let s = last(&lock);
        assert_eq!(s.debugging_open, Some(false));
        assert!(s.to_json().contains("\"debuggingOpen\":false"));

        // Unchanged inside the heartbeat: nothing new to say.
        assert!(!poll_once_locked(&lock, t + 2).status_emitted);

        set(&lock, Some(true));
        assert!(
            poll_once_locked(&lock, t + 3).status_emitted,
            "change ⇒ emit"
        );
        assert_eq!(last(&lock).debugging_open, Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- STATUS seq -------------------------------------------------------

    /// Every emitted STATUS carries a `seq`, strictly increasing, stored
    /// before publishing, and it survives a restart with the clock set back.
    #[test]
    fn status_seq_is_stamped_increasing_and_survives_a_restart() {
        let (mut w, base) = relay_paired("seq");
        let mock = charter_sys::relay::MockRelayTransport::new();
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));
        let seq = |lock: &Mutex<Option<Warden>>| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_status_for_tests()
                .and_then(|s| s.seq)
                .expect("seq stamped")
        };
        let t = NOW as u64;
        assert!(poll_once_locked(&lock, t).status_emitted);
        let a = seq(&lock);
        assert!(a > 1_000_000_000_000, "seeded from the clock in ms: {a}");
        assert_eq!(load_status_seq(&base), Some(a), "stored before publishing");
        assert!(poll_once_locked(&lock, t + 61).status_emitted);
        let b = seq(&lock);
        assert_eq!(b, a + 1);

        // Restart with the stored value far above any clock: it wins.
        drop(lock);
        store_status_seq(&base, u64::MAX / 2).unwrap();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        w.wire_test_relay(mock).unwrap();
        let lock = Mutex::new(Some(w));
        assert!(poll_once_locked(&lock, t + 122).status_emitted);
        assert_eq!(seq(&lock), u64::MAX / 2 + 1);

        // A torn file reads as missing, not as zero.
        std::fs::write(status_seq_path(&base), b"12\x00junk").unwrap();
        assert_eq!(load_status_seq(&base), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// The local link (v1), end to end: an in-process guardian carrier listener
/// on 127.0.0.1, this warden's link connecting out to it, and a relay set
/// that reaches nothing — so everything below arrives over the link alone.
#[cfg(test)]
mod link_loop_tests {
    use super::*;
    use charter_link::{
        AckResult, DeliveryState, GuardianEvent, GuardianLink, GuardianLinkConfig, SendState,
    };
    use charter_sys::relay::{
        Filter, MockRelayTransport, PublishOutcome, RelayIoError, RelayTransport, RelayUrl,
    };
    use charter_transport::nip59::{self, Rumor, WrapRandomness};
    use charter_verify::test_support::{ClauseBuilder, TestGuardian};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The pinned test guardian's raw secret (`TestGuardian::new()`).
    fn guardian_sk() -> [u8; 32] {
        let mut s = [0u8; 32];
        s[31] = 0x11;
        s
    }

    fn temp_base(label: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("charter-jni-link-{}-{}", std::process::id(), label));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn wall() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn locked(decisions: &[dto::ChildDecision]) -> bool {
        decisions.first().map(|d| d.locked).unwrap_or(false)
    }

    /// A relay set that is down until switched up: queries are
    /// `Unreachable`, publishes fail. Up, it is the shared in-memory mock.
    #[derive(Clone)]
    struct SwitchRelay {
        store: MockRelayTransport,
        up: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl RelayTransport for SwitchRelay {
        async fn publish(
            &self,
            relays: &[RelayUrl],
            ev: NostrEvent,
        ) -> Vec<(RelayUrl, PublishOutcome)> {
            if self.up.load(Ordering::SeqCst) {
                self.store.publish(relays, ev).await
            } else {
                relays
                    .iter()
                    .map(|r| (r.clone(), PublishOutcome::Failed("unreachable".into())))
                    .collect()
            }
        }
        async fn query(
            &self,
            relays: &[RelayUrl],
            filter: Filter,
        ) -> Result<Vec<NostrEvent>, RelayIoError> {
            if self.up.load(Ordering::SeqCst) {
                self.store.query(relays, filter).await
            } else {
                Err(RelayIoError::Unreachable("down".into()))
            }
        }
    }

    struct Rig {
        home: crate::link::WardenHome,
        carrier: Arc<GuardianLink>,
        _grt: tokio::runtime::Runtime,
        guardian: TestGuardian,
        machine: PubKey,
        relay: SwitchRelay,
        t0: u64,
        dirs: Vec<PathBuf>,
    }

    impl Rig {
        fn new(label: &str) -> Rig {
            let base = temp_base(label);
            let gdir = temp_base(&format!("{label}-carrier"));
            let guardian = TestGuardian::new();
            let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
            let t0 = wall();
            let uri = format!(
                "bunker://{}?relay=wss://relay.example&kind=charter",
                guardian.pubkey().to_hex()
            );
            w.pair(&uri, t0 - 600).unwrap();
            let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
            let relay = SwitchRelay {
                store: MockRelayTransport::new(),
                up: Arc::new(AtomicBool::new(false)),
            };
            let home: crate::link::WardenHome = Box::leak(Box::new(Mutex::new(None)));
            w.wire_test_relay_with_link(relay.clone(), home).unwrap();
            *home.lock().unwrap() = Some(w);

            let grt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let carrier = GuardianLink::start(
                GuardianLinkConfig {
                    guardian_sk: zeroize::Zeroizing::new(guardian_sk()),
                    state_dir: gdir.clone(),
                    preferred_port: 0,
                    allow_loopback: true,
                },
                vec![machine],
                grt.handle(),
            )
            .unwrap();
            let rig = Rig {
                home,
                carrier,
                _grt: grt,
                guardian,
                machine,
                relay,
                t0,
                dirs: vec![base, gdir],
            };
            rig.with(|w| {
                w.link_discovered(&format!(
                    r#"{{"addrs":["127.0.0.1:{}"]}}"#,
                    rig.carrier.port()
                ))
                .unwrap()
            });
            assert!(
                rig.wait(10, || rig.state()["connected"] == true),
                "the ward link never came up: {}",
                rig.state()
            );
            rig
        }

        fn with<T>(&self, f: impl FnOnce(&mut Warden) -> T) -> T {
            f(self.home.lock().unwrap().as_mut().expect("warden"))
        }

        fn state(&self) -> serde_json::Value {
            serde_json::from_str(&self.with(|w| w.link_state_json())).unwrap()
        }

        fn wait(&self, secs: u64, mut f: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                if f() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            f()
        }

        fn wrap(&self, ev: &NostrEvent, seed: u8) -> NostrEvent {
            let at = wall();
            nip59::wrap(
                &Rumor::from_signed_event(ev),
                &guardian_sk(),
                self.machine.as_bytes(),
                &WrapRandomness {
                    ephemeral_secret: [seed; 32],
                    seal_nonce: [seed.wrapping_add(1); 32],
                    wrap_nonce: [seed.wrapping_add(2); 32],
                    seal_created_at: at,
                    wrap_created_at: at,
                },
            )
            .expect("wrap")
        }

        /// Send `wrap` over the link and return the ward's signed ACK result
        /// (the carrier verified its signature before recording it).
        fn send_acked(&self, wrap: &NostrEvent) -> AckResult {
            assert_eq!(
                self.carrier.send(&self.machine, wrap.clone()),
                SendState::Sent
            );
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                for e in self.carrier.next_events(Duration::from_millis(200)) {
                    if let GuardianEvent::Delivery {
                        wrap: id,
                        state: DeliveryState::Acked(r),
                        ..
                    } = e
                    {
                        if id == wrap.id {
                            return r;
                        }
                    }
                }
            }
            panic!("no ACK for {}", wrap.id.to_hex());
        }

        /// The first inbound inner event of `kind` in the carrier's inbox,
        /// opened with the guardian key.
        fn inbox_rumor(&self, kind: u16) -> Option<Rumor> {
            self.carrier.inbox().into_iter().find_map(|e| {
                nip59::unwrap_with_author(&e.wrap, &guardian_sk(), wall(), nip59::MAX_JITTER_SECS)
                    .ok()
                    .map(|(r, _)| r)
                    .filter(|r| r.kind == kind)
            })
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.carrier.shutdown();
            *self.home.lock().unwrap_or_else(|p| p.into_inner()) = None;
            for d in &self.dirs {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn open_all_week(issued_at: u64) -> serde_json::Value {
        let day = json!([{"start": "00:00", "end": "23:59"}]);
        json!({
            "v": 1, "tz": "Europe/London",
            "weekly": {"mon": day, "tue": day, "wed": day, "thu": day,
                       "fri": day, "sat": day, "sun": day},
            "issuedAt": issued_at
        })
    }

    /// M5: the network the guardian was found on is kept for binding every
    /// outbound socket; a body without one (an older caller) keeps it, and 0
    /// returns to default routing.
    #[test]
    fn the_discovered_network_handle_is_kept_for_the_sockets() {
        let rig = Rig::new(concat!(module_path!(), line!()));
        let port = rig.carrier.port();
        let handle = || rig.with(|w| w.link.as_ref().expect("link").net_handle());
        assert_eq!(handle(), 0, "default routing until a network is named");
        rig.with(|w| {
            w.link_discovered(&format!(
                r#"{{"addrs":["127.0.0.1:{port}"],"netHandle":432902426637}}"#
            ))
        })
        .unwrap();
        assert_eq!(handle(), 432_902_426_637);
        rig.with(|w| w.link_discovered(&format!(r#"{{"addrs":["127.0.0.1:{port}"]}}"#)))
            .unwrap();
        assert_eq!(handle(), 432_902_426_637, "an older body keeps it");
        rig.with(|w| w.link_discovered(r#"{"addrs":[],"netHandle":0}"#))
            .unwrap();
        assert_eq!(handle(), 0);
    }

    /// L3: link generations are process-wide, so a second warden in the same
    /// process (`charterShutdown` then `charterInit`) never reuses one an
    /// ingest from the first may still be finishing under.
    #[test]
    fn link_generations_never_repeat_across_wardens() {
        let a = Rig::new(concat!(module_path!(), line!(), "a"));
        let b = Rig::new(concat!(module_path!(), line!(), "b"));
        let (ga, gb) = (a.state()["gen"].clone(), b.state()["gen"].clone());
        assert!(ga.as_u64().is_some() && gb.as_u64().is_some());
        assert_ne!(ga, gb);
    }

    #[test]
    fn a_clause_over_the_link_is_stored_mirrored_and_acked_applied() {
        let rig = Rig::new(concat!(module_path!(), line!()));
        let t0 = rig.t0;
        let subj = rig.machine.to_hex();
        assert!(!rig.with(|w| locked(&w.tick(Some(&subj), true, t0 as i64, None))));

        let sched = ClauseBuilder::schedule(t0 - 50)
            .body(json!({"v":1,"tz":"Europe/London","paused":true,"weekly":{},"issuedAt": t0 - 50}))
            .build(&rig.guardian);
        let wrap = rig.wrap(&sched, 20);
        assert_eq!(rig.send_acked(&wrap), AckResult::Applied);

        rig.with(|w| {
            assert!(
                locked(&w.tick(Some(&subj), true, t0 as i64 + 1, None)),
                "the paused schedule from the link is enforced"
            );
            let mirrored = w
                .machine_clauses
                .get_clause(charter_proto::ClauseKind::Schedule.store_key())
                .unwrap()
                .expect("mirrored into the machine-wide store");
            assert!(mirrored.contains("\"paused\":true"), "{mirrored}");
        });
        assert_eq!(rig.state()["appliedSeq"], 1);

        // The same clause in a fresh wrap (the carrier records one ACK per
        // wrap id): verified, already held.
        assert_eq!(rig.send_acked(&rig.wrap(&sched, 25)), AckResult::Unchanged);
        assert_eq!(
            rig.state()["appliedSeq"],
            1,
            "only `applied` moves the count"
        );

        // A clause signed by someone else is refused, and changes nothing.
        let forger = TestGuardian::from_seed(0x22);
        let forged = ClauseBuilder::schedule(t0 - 10)
            .body(json!({"v":1,"tz":"Europe/London","weekly":{},"issuedAt": t0 - 10}))
            .build(&forger);
        assert_eq!(rig.send_acked(&rig.wrap(&forged, 30)), AckResult::Refused);
        assert!(rig.with(|w| locked(&w.tick(Some(&subj), true, t0 as i64 + 2, None))));
    }

    #[test]
    fn a_request_reaches_the_carrier_with_relays_unreachable() {
        use charter_primitives::kinds::CHARTER_DEVICE_REQUEST;
        let rig = Rig::new(concat!(module_path!(), line!()));
        let req_id = rig
            .with(|w| {
                w.submit_request(
                    "time.extend",
                    "{\"minutesRequested\":15,\"reason\":\"\",\"limitHit\":\"budget\"}",
                )
            })
            .expect("submit");
        assert!(
            rig.wait(10, || rig.inbox_rumor(CHARTER_DEVICE_REQUEST).is_some()),
            "the REQUEST never reached the carrier"
        );
        let r = rig.inbox_rumor(CHARTER_DEVICE_REQUEST).unwrap();
        let p = charter_proto::RequestPayload::from_json(&r.content).unwrap();
        assert_eq!(p.req_id.to_hex(), req_id);
        // The relay set reaches nothing (`SwitchRelay` is down), so the link
        // carried it alone.
        assert!(!rig.relay.up.load(Ordering::SeqCst));
        // The carrier's OK takes it out of the ward's link outbox.
        assert!(
            rig.wait(10, || rig.state()["outbox"] == 0),
            "{}",
            rig.state()
        );
    }

    #[test]
    fn a_time_extend_grant_over_the_link_extends_once_despite_the_relay_copy() {
        use charter_primitives::kinds::CHARTER_DEVICE_REQUEST;
        use charter_proto::OpType;
        use charter_spine::lifecycle::RequestState;
        use charter_verify::test_support::GrantBuilder;

        let rig = Rig::new(concat!(module_path!(), line!()));
        let t0 = rig.t0;
        let subj = rig.machine.to_hex();
        let sched = ClauseBuilder::schedule(t0 - 500)
            .body(open_all_week(t0 - 500))
            .build(&rig.guardian);
        let budget = ClauseBuilder::budget(t0 - 499)
            .body(json!({"v": 1, "tz": "Europe/London", "dailyMinutes": 1, "issuedAt": t0 - 499}))
            .build(&rig.guardian);
        assert_eq!(rig.send_acked(&rig.wrap(&sched, 20)), AckResult::Applied);
        assert_eq!(rig.send_acked(&rig.wrap(&budget, 30)), AckResult::Applied);

        // Burn the minute, then ask for more.
        rig.with(|w| {
            w.tick(Some(&subj), true, t0 as i64, None);
            assert!(locked(&w.tick(Some(&subj), true, t0 as i64 + 300, None)));
            w.submit_request(
                "time.extend",
                "{\"minutesRequested\":30,\"reason\":\"\",\"limitHit\":\"budget\"}",
            )
            .expect("submit");
        });
        assert!(rig.wait(10, || rig.inbox_rumor(CHARTER_DEVICE_REQUEST).is_some()));
        let request = charter_proto::RequestPayload::from_json(
            &rig.inbox_rumor(CHARTER_DEVICE_REQUEST).unwrap().content,
        )
        .unwrap();
        assert_eq!(request.op, OpType::TimeExtend);

        let now = wall();
        let mut gb = GrantBuilder::install_allow(request.req_id, request.nonce)
            .op(OpType::TimeExtend)
            .params(json!({"minutesGranted": 30, "limitHit": "budget"}))
            .ts(now)
            .exp(now + 240);
        gb.created_at = now;
        let grant = gb.build(&rig.guardian);
        let grant_wrap = rig.wrap(&grant, 40);
        let seq_before = rig.state()["appliedSeq"].as_u64().unwrap();
        assert_eq!(rig.send_acked(&grant_wrap), AckResult::Applied);
        assert_eq!(rig.state()["appliedSeq"].as_u64().unwrap(), seq_before + 1);

        let first = rig.with(|w| {
            let d = w.tick(Some(&subj), true, t0 as i64 + 310, None);
            assert!(!locked(&d), "the extension over the link unlocks");
            assert_eq!(w.list_requests(10)[0].state, RequestState::Enacted);
            d[0].remaining_secs
        });

        // Relays come back and serve the identical wrap: nothing changes.
        rig.relay.up.store(true, Ordering::SeqCst);
        rig.relay.store.inject(grant_wrap.clone());
        let r = poll_once_locked(rig.home, wall());
        assert!(r.polled, "{}", r.reason);
        let second = rig.with(|w| {
            let d = w.tick(Some(&subj), true, t0 as i64 + 311, None);
            assert_eq!(w.list_requests(10)[0].state, RequestState::Enacted);
            d[0].remaining_secs
        });
        assert!(
            second <= first,
            "the relay copy must not extend again: {first}s then {second}s"
        );
        // And the grant again in a fresh wrap: already answered.
        assert_eq!(rig.send_acked(&rig.wrap(&grant, 45)), AckResult::Unchanged);
    }

    #[test]
    fn a_release_over_the_link_unpairs_but_a_forged_one_does_not() {
        use charter_primitives::kinds::CHARTER_DEVICE_RELEASE;
        let rig = Rig::new(concat!(module_path!(), line!()));
        let t0 = rig.t0;
        let subj = rig.machine.to_hex();
        let sched = ClauseBuilder::schedule(t0 - 50)
            .body(json!({"v":1,"tz":"Europe/London","paused":true,"weekly":{},"issuedAt": t0 - 50}))
            .build(&rig.guardian);
        assert_eq!(rig.send_acked(&rig.wrap(&sched, 20)), AckResult::Applied);
        assert!(rig.with(|w| locked(&w.tick(Some(&subj), true, t0 as i64, None))));

        let release = |signer: &charter_sys::signer::SeedSigner| {
            let payload = charter_proto::ReleasePayload {
                v: 1,
                machine: rig.machine,
                issued_at: t0,
            };
            charter_verify::test_support::sign_event(
                signer,
                CHARTER_DEVICE_RELEASE,
                t0,
                vec![charter_primitives::kinds::marker_tag()],
                payload.to_json(),
            )
        };

        // Sealed with the guardian's key but signed by an attacker.
        let attacker = charter_sys::signer::SeedSigner::from_seed(0x99);
        let forged = rig.wrap(&release(&attacker), 40);
        assert_eq!(rig.send_acked(&forged), AckResult::Refused);
        rig.with(|w| {
            assert!(w.pairing_state().paired, "a forged release must not unpair");
            assert!(locked(&w.tick(Some(&subj), true, t0 as i64 + 1, None)));
        });
        assert_eq!(rig.state()["running"], true);
        assert!(
            rig.dirs[0].join("link-peer.json").exists(),
            "handshake remembered"
        );

        // A task still holding the broker (a relay round, a link ingest in
        // flight) when the release lands.
        let old_broker = rig
            .with(|w| w.link_broker(w.link_gen))
            .expect("the live broker");

        // The guardian's own release, over the link alone.
        let genuine = rig.wrap(&release(&rig.guardian.signer), 50);
        let seq_before = rig.state()["appliedSeq"].as_u64().unwrap();
        assert_eq!(rig.send_acked(&genuine), AckResult::Applied);

        // M1: that broker writes nothing after the release, though the clause
        // still verifies against the released guardian.
        let later = ClauseBuilder::schedule(t0 - 10)
            .body(json!({"v":1,"tz":"Europe/London","paused":true,"weekly":{},"issuedAt": t0 - 10}))
            .build(&rig.guardian);
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(old_broker.ingest_local(
                &rig.wrap(&later, 60),
                charter_spine::LocalIngestOptions {
                    handle_release: false,
                },
            ));
        assert_eq!(out.result, AckResult::Refused, "refused after the release");
        drop(old_broker);
        rig.with(|w| {
            assert_eq!(
                w.child_clauses
                    .get_child_clause(&subj, charter_proto::ClauseKind::Schedule.store_key())
                    .unwrap(),
                None,
                "nothing written back into the wiped store"
            );
        });
        rig.with(|w| {
            assert!(
                !w.pairing_state().paired,
                "unpaired by the guardian release"
            );
            assert!(!locked(&w.tick(Some(&subj), true, t0 as i64 + 2, None)));
        });
        let st = rig.state();
        assert_eq!(
            st["running"], false,
            "the link stops with the pairing: {st}"
        );
        assert_eq!(st["appliedSeq"].as_u64().unwrap(), seq_before + 1);
        // Its remembered guardian address goes with it once it has stopped.
        let peer = rig.dirs[0].join("link-peer.json");
        assert!(
            rig.wait(10, || !peer.exists()),
            "link state wiped on unpair"
        );
    }

    /// A screen-lock reset over the link alone: the ACK says what the device
    /// did with it (never `ignored`), an accepted one is parked for Kotlin and
    /// bumps the applied count (Kotlin's cue to tick at once), and a resend in
    /// a fresh wrap, a forgery and a stale one each get their own answer.
    #[test]
    fn a_screen_lock_reset_over_the_link_is_acked_by_what_the_device_did() {
        use charter_primitives::kinds::CHARTER_DEVICE_SCREEN_LOCK_RESET;
        let rig = Rig::new(concat!(module_path!(), line!()));
        let reset = |signer: &charter_sys::signer::SeedSigner, id: &str, issued_at: u64| {
            let (epk, new_pin_sealed) = charter_transport::seal_screen_lock_pin(
                "123456",
                &[0x5E; 32],
                &rig.machine,
                &[0x6F; 32],
            )
            .unwrap();
            let payload = charter_proto::ScreenLockResetPayload {
                v: 1,
                id: id.into(),
                machine: rig.machine,
                issued_at,
                epk,
                new_pin_sealed,
            };
            charter_verify::test_support::sign_event(
                signer,
                CHARTER_DEVICE_SCREEN_LOCK_RESET,
                issued_at,
                vec![charter_primitives::kinds::marker_tag()],
                payload.to_json(),
            )
        };
        let id = "0123456789abcdef0123456789abcdef";
        let now = wall();
        let genuine = reset(&rig.guardian.signer, id, now);
        let seq_before = rig.state()["appliedSeq"].as_u64().unwrap();
        assert_eq!(rig.send_acked(&rig.wrap(&genuine, 20)), AckResult::Applied);
        assert_eq!(rig.state()["appliedSeq"].as_u64().unwrap(), seq_before + 1);
        let taken = rig.with(|w| w.take_screen_lock_reset());
        let v: serde_json::Value = serde_json::from_str(&taken).unwrap();
        assert_eq!(v["id"], id);
        assert_eq!(v["newPin"], "123456");
        assert_eq!(v["ts"], now);

        // The same reset again, in a fresh wrap: already answered.
        assert_eq!(
            rig.send_acked(&rig.wrap(&genuine, 30)),
            AckResult::Unchanged
        );
        assert!(rig.with(|w| w.take_screen_lock_reset()).is_empty());

        // Sealed by the guardian, signed by someone else: nothing recorded.
        let attacker = charter_sys::signer::SeedSigner::from_seed(0x99);
        let forged = reset(&attacker, "1123456789abcdef0123456789abcdef", now + 1);
        assert_eq!(rig.send_acked(&rig.wrap(&forged, 40)), AckResult::Refused);

        // Dated over five minutes ahead of the ward's clock (the rig paired
        // ten minutes ago, so an hour-old one would predate the pairing and be
        // void): recorded as `rejected_time`, ACKed expired.
        let ahead = reset(
            &rig.guardian.signer,
            "2123456789abcdef0123456789abcdef",
            now + 400,
        );
        assert_eq!(rig.send_acked(&rig.wrap(&ahead, 50)), AckResult::Expired);
        let results: Vec<(String, String)> = rig.with(|w| {
            w.build_status(wall())
                .unwrap()
                .screen_lock_resets
                .unwrap()
                .into_iter()
                .map(|o| (o.id, o.result))
                .collect()
        });
        assert_eq!(
            results,
            vec![
                (
                    "2123456789abcdef0123456789abcdef".to_string(),
                    "rejected_time".to_string()
                ),
                (id.to_string(), "accepted".to_string()),
            ]
        );
        assert!(rig.with(|w| w.take_screen_lock_reset()).is_empty());
    }
}

/// Times (§Times) on the Android ward: the routing, the fail directions and the
/// ward-facing copy, end to end through `tick` / `time_left` / STATUS /
/// `app_policy` / `web_dns_plan`. The pure arithmetic is pinned in
/// `times::tests`; this module pins that the WARDEN wires it.
#[cfg(test)]
mod times_tests {
    use super::*;
    use charter_proto::ClauseKind;
    use serde_json::json;

    // Mon 2026-06-29, Europe/London (BST): T0 is 18:00 local.
    const T0: i64 = 1_782_752_400;
    const H: i64 = 3600;

    fn warden(
        tag: &str,
        windows: serde_json::Value,
        times: Option<serde_json::Value>,
    ) -> (Warden, String) {
        let base =
            std::env::temp_dir().join(format!("charter-times-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x44; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        put(
            &w,
            &hex,
            ClauseKind::Schedule,
            json!({
                "v": 1, "tz": "Europe/London", "weekly": { "mon": windows }, "issuedAt": 1
            }),
        );
        if let Some(t) = times {
            put(&w, &hex, ClauseKind::Times, t);
        }
        (w, hex)
    }

    fn put(w: &Warden, hex: &str, kind: ClauseKind, body: serde_json::Value) {
        w.child_clauses
            .put_child_clause(hex, kind.store_key(), 1, &body.to_string())
            .expect("stored");
    }

    fn times_body(counts: bool) -> serde_json::Value {
        json!({
            "v": 1, "issuedAt": 1,
            "times": [
                { "id": "learning", "label": "Learning time", "posture": "onlyThese",
                  "apps": ["com.khan.app"],
                  "sites": [{ "id": "khan-academy", "label": "Khan Academy", "kind": "site",
                              "url": "https://www.khanacademy.org/",
                              "domains": ["khanacademy.org", "kastatic.org"] }],
                  "countsAgainstBudget": counts },
                { "id": "reading", "label": "Reading time", "posture": "everythingExcept",
                  "blockApps": ["com.video"], "unblockApps": ["com.game"] }
            ]
        })
    }

    /// Free 16:00-19:00 carved by Learning 17:00-18:00.
    fn carved() -> serde_json::Value {
        json!([
            { "start": "16:00", "end": "19:00" },
            { "start": "17:00", "end": "18:00", "time": "learning" }
        ])
    }

    fn locked(d: &[dto::ChildDecision]) -> bool {
        d[0].locked
    }

    #[test]
    fn a_tagged_window_runs_its_time_and_every_reader_agrees() {
        let (mut w, hex) = warden("window", carved(), Some(times_body(false)));
        let d = w.tick(Some(&hex), true, T0 - 90 * 60, None);
        assert!(!locked(&d), "16:30 is Free time");
        assert_eq!(d[0].active_time, None);

        let now = T0 - 30 * 60; // 17:30
        let d = w.tick(Some(&hex), true, now, None);
        assert!(!locked(&d));
        assert_eq!(d[0].active_time.as_deref(), Some("learning"));
        assert_eq!(d[0].active_label.as_deref(), Some("Learning time"));
        let st = w.build_status(now as u64).expect("status");
        assert_eq!(st.active_time.as_deref(), Some("learning"));
        assert_eq!(st.window_left_secs, 1800, "to the end of the Learning span");
        assert_eq!(w.time_left(now).active_time.as_deref(), Some("learning"));

        // The home view names the time, when it ends and what it allows.
        let v: serde_json::Value = serde_json::from_str(&w.schedule_view(now)).unwrap();
        assert_eq!(v["timeLine"], "Learning time until 18:00");
        let allowed = v["allowed"].as_array().unwrap();
        assert!(allowed.iter().any(|a| a == "Khan Academy"), "{allowed:?}");

        // Back to Free after the carve, and STATUS drops activeTime.
        let d = w.tick(Some(&hex), true, T0 + 30 * 60, None);
        assert_eq!(d[0].active_time, None);
        assert_eq!(
            w.build_status((T0 + 1800) as u64).unwrap().active_time,
            None
        );
    }

    #[test]
    fn an_unknown_tag_locks_at_the_tick_and_the_lock_says_so() {
        // No `times` clause at all: the classic evaluator calls this window
        // open, which is exactly the fail-open this must not repeat.
        let (mut w, hex) = warden(
            "unknown",
            json!([{ "start": "16:00", "end": "19:00", "time": "ghost" }]),
            None,
        );
        let now = T0 - 30 * 60;
        let d = w.tick(Some(&hex), true, now, None);
        assert!(locked(&d), "an undefined time never opens as Free");
        assert_eq!(d[0].reason, "schedule");
        assert!(w.time_left(now).locked);
        assert!(w.build_status(now as u64).unwrap().locked);
        assert_eq!(
            w.lock_info(now).title,
            "Nothing is set up for this time yet"
        );
    }

    #[test]
    fn the_lock_names_the_next_time() {
        let (mut w, hex) = warden(
            "next",
            json!([
                { "start": "09:00", "end": "12:00", "time": "learning" },
                { "start": "16:00", "end": "19:00" }
            ]),
            Some(times_body(false)),
        );
        let now = T0 - 10 * H; // 08:00
        assert!(locked(&w.tick(Some(&hex), true, now, None)));
        assert_eq!(
            w.lock_info(now).title,
            "Locked until Learning time at 09:00"
        );
        let now = T0 - 3 * H; // 15:00
        w.tick(Some(&hex), true, now, None);
        assert_eq!(w.lock_info(now).title, "Locked until Free time at 16:00");
        // A ward that uses no times keeps the classic copy.
        let (mut w, hex) = warden(
            "classic",
            json!([{ "start": "16:00", "end": "19:00" }]),
            None,
        );
        w.tick(Some(&hex), true, T0 + 3 * H, None);
        assert_eq!(w.lock_info(T0 + 3 * H).title, "Outside allowed hours");
    }

    #[test]
    fn the_ask_offers_types_and_defaults_by_the_schedule() {
        let (mut w, hex) = warden("ask", carved(), Some(times_body(false)));
        // After the Learning span ended, inside the Free window that follows it.
        let now = T0 + 30 * 60; // 18:30
        w.tick(Some(&hex), true, now, None);
        // Not locked, so ask copy is not shown, but the offer is still derived.
        let info = w.lock_info(now);
        let ids: Vec<&str> = info.ask_times.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["free", "learning", "reading"]);
        assert_eq!(info.ask_times[0].label, "Free time");
        // Inside a window the default is that window's time.
        assert_eq!(info.default_ask_time.as_deref(), Some("free"));
        // A child with no named time sees the untyped ask it always had.
        let (mut w, hex) = warden(
            "ask-none",
            json!([{ "start": "16:00", "end": "17:00" }]),
            None,
        );
        w.tick(Some(&hex), true, T0, None);
        let info = w.lock_info(T0);
        assert!(info.ask_times.is_empty() && info.default_ask_time.is_none());
    }

    fn gift(w: &Warden, hex: &str, id: &str, time: Option<&str>) {
        let mut body = json!({
            "v": 1, "issuedAt": T0 as u64 - 60, "id": id, "minutes": 30,
            "expiresAt": T0 as u64 + 6 * 3600
        });
        if let Some(t) = time {
            body["time"] = json!(t);
        }
        put(w, hex, ClauseKind::Gift, body);
    }

    #[test]
    fn a_typed_gift_lands_in_its_pool_and_runs_as_that_time() {
        let (mut w, hex) = warden(
            "gift",
            json!([{ "start": "16:00", "end": "17:00" }]),
            Some(times_body(false)),
        );
        assert!(
            locked(&w.tick(Some(&hex), true, T0, None)),
            "18:00 is outside"
        );
        gift(&w, &hex, "g1", Some("learning"));
        let d = w.tick(Some(&hex), true, T0 + 1, None);
        assert!(!locked(&d), "30 minutes of Learning time unlock the device");
        assert_eq!(d[0].active_time.as_deref(), Some("learning"));
        assert!(
            d[0].effects
                .iter()
                .any(|e| matches!(e, dto::Effect::Granted { minutes: 30 })),
            "the ward hears the yes"
        );
        // Free's own pools were not touched: it lands in the TIME's pool.
        let e = w.extension.as_ref().unwrap();
        assert_eq!(e.schedule_extra_secs(T0 + 1), 0);
        assert!(e.time_extra_secs(T0 + 1, "learning") > 0);
        // It burns off wall clock while it carries the device, and re-locks.
        w.tick(Some(&hex), true, T0 + 61, None);
        let left = w
            .extension
            .as_ref()
            .unwrap()
            .time_extra_secs(T0 + 61, "learning");
        assert!(left <= 1800 - 60, "burned, got {left}");
        // (A tick credits at most MAX_TICK_ELAPSED_SECS, so walk the clock.)
        let mut t = T0 + 61;
        let mut last = false;
        while t < T0 + 2400 {
            t += 120;
            last = locked(&w.tick(Some(&hex), true, t, None));
        }
        assert!(last, "the pool ran out, so it locks again");
    }

    #[test]
    fn a_gift_naming_an_unknown_time_enacts_nothing() {
        let (mut w, hex) = warden(
            "gift-unknown",
            json!([{ "start": "16:00", "end": "17:00" }]),
            Some(times_body(false)),
        );
        w.tick(Some(&hex), true, T0, None);
        gift(&w, &hex, "g1", Some("ghost"));
        let d = w.tick(Some(&hex), true, T0 + 1, None);
        assert!(locked(&d), "an unknown id is NOT the groupId fallback");
        assert!(!d[0]
            .effects
            .iter()
            .any(|e| matches!(e, dto::Effect::Granted { .. })));
        assert_eq!(w.extension.as_ref().unwrap().schedule_extra_secs(T0 + 1), 0);
    }

    #[test]
    fn an_untyped_gift_and_a_free_typed_one_land_on_frees_schedule_pool() {
        for (tag, time) in [("gift-free-a", None), ("gift-free-b", Some("free"))] {
            let (mut w, hex) = warden(
                tag,
                json!([{ "start": "16:00", "end": "17:00" }]),
                Some(times_body(false)),
            );
            w.tick(Some(&hex), true, T0, None);
            gift(&w, &hex, "g1", time);
            let d = w.tick(Some(&hex), true, T0 + 1, None);
            assert!(!locked(&d), "{tag}");
            assert_eq!(d[0].active_time, None, "{tag}: Free time");
            assert!(
                w.extension.as_ref().unwrap().schedule_extra_secs(T0 + 1) > 0,
                "{tag}"
            );
        }
    }

    #[test]
    fn a_typed_time_extend_grant_lands_in_its_pool_and_an_unknown_id_in_none() {
        use charter_spine::multi_child::PendingExtension;
        for (tag, time, expect_unlocked) in [
            ("grant-known", "learning", true),
            ("grant-unknown", "ghost", false),
        ] {
            let (mut w, hex) = warden(
                tag,
                json!([{ "start": "16:00", "end": "17:00" }]),
                Some(times_body(false)),
            );
            w.tick(Some(&hex), true, T0, None);
            w.inbox.lock().unwrap().push(PendingExtension {
                req_id: format!("req-{tag}"),
                minutes: 30,
                dim: None,
                bucket_id: None,
                time_id: Some(time.to_string()),
                at: T0 + 1,
            });
            let d = w.tick(Some(&hex), true, T0 + 1, None);
            assert_eq!(!locked(&d), expect_unlocked, "{tag}");
            if expect_unlocked {
                assert_eq!(d[0].active_time.as_deref(), Some("learning"));
            }
            assert_eq!(
                w.extension.as_ref().unwrap().schedule_extra_secs(T0 + 1),
                0,
                "{tag}"
            );
        }
    }

    #[test]
    fn a_budget_spent_child_is_unlocked_by_a_named_pool_as_that_time() {
        let (mut w, hex) = warden(
            "budget-pool",
            json!([{ "start": "16:00", "end": "19:00" }]),
            Some(times_body(false)),
        );
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 5, "weekStart": "mon", "issuedAt": 1
            }),
        );
        let t = T0 - 30 * 60;
        // Spend the 5 minutes.
        w.tick(Some(&hex), true, t, None);
        w.tick(Some(&hex), true, t + 290, None);
        w.tick(Some(&hex), true, t + 590, None);
        let d = w.tick(Some(&hex), true, t + 600, None);
        assert!(locked(&d), "budget spent inside a Free window");
        assert_eq!(d[0].reason, "budget");
        gift(&w, &hex, "g1", Some("learning"));
        let d = w.tick(Some(&hex), true, t + 601, None);
        assert!(!locked(&d));
        assert_eq!(d[0].active_time.as_deref(), Some("learning"));
    }

    fn used_today(w: &Warden, now: i64) -> u64 {
        w.usage.as_ref().unwrap().used_today(now)
    }

    #[test]
    fn a_time_that_does_not_count_charges_neither_the_budget_nor_a_bucket() {
        let buckets = json!({"v": 1, "tz": "Europe/London", "paused": false, "issuedAt": 1,
            "buckets": [{"id": "play", "label": "Play", "apps": ["com.play"], "dailyMinutes": 60}]});
        // Learning (17:00-18:00) is the window: tick across it with the
        // bucketed app in the foreground.
        let (mut w, hex) = warden("nocharge", carved(), Some(times_body(false)));
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 600, "weekStart": "mon", "issuedAt": 1
            }),
        );
        put(&w, &hex, ClauseKind::Buckets, buckets.clone());
        let t = T0 - 50 * 60; // 17:10
        for i in 0..3 {
            w.tick(Some(&hex), true, t + i * 60, Some("com.play"));
        }
        assert_eq!(
            used_today(&w, t + 120),
            0,
            "Learning time is not charged to the budget"
        );
        assert_eq!(
            w.usage
                .as_ref()
                .unwrap()
                .app_bucket_today_secs(t + 120, "play"),
            0
        );

        // The same ticks in plain Free time ARE charged.
        let (mut w, hex) = warden(
            "charge",
            json!([{ "start": "16:00", "end": "19:00" }]),
            Some(times_body(false)),
        );
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 600, "weekStart": "mon", "issuedAt": 1
            }),
        );
        put(&w, &hex, ClauseKind::Buckets, buckets);
        for i in 0..3 {
            w.tick(Some(&hex), true, t + i * 60, Some("com.play"));
        }
        assert_eq!(used_today(&w, t + 120), 120);
        assert_eq!(
            w.usage
                .as_ref()
                .unwrap()
                .app_bucket_today_secs(t + 120, "play"),
            120
        );
    }

    #[test]
    fn use_in_a_non_counting_time_is_not_journalled_or_pooled() {
        // The active-minutes journal is what STATUS reports and what the
        // budget's cross-device union reads, so a second of it is a second of
        // budget on every device.
        let (mut w, hex) = warden("nojournal", carved(), Some(times_body(false)));
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 600, "weekStart": "mon", "issuedAt": 1
            }),
        );
        let t = T0 - 55 * 60; // 17:05, inside Learning (17:00-18:00)
        for i in 0..50 {
            w.tick(Some(&hex), true, t + i * 60, None);
        }
        let u = w.usage.as_ref().unwrap();
        let end = t + 50 * 60;
        assert!(
            u.minutes_today(end).is_empty(),
            "a time that does not count journals nothing"
        );
        assert_eq!(u.used_today(end), 0);
        // So a sibling's view cannot be charged for it: the union of an empty
        // journal with an empty elsewhere-view is empty.
        assert_eq!(
            u.minutes_today(end)
                .union(&charter_schedule::MinuteSet::default())
                .count(),
            0
        );
        let st = w.build_status(end as u64).expect("status");
        assert!(st.active_minutes_today.is_none());
        assert!(st.chargeable_minutes_today.is_none());

        // The same ticks in Free time ARE journalled (the control).
        let (mut w, hex) = warden(
            "journal",
            json!([{ "start": "16:00", "end": "19:00" }]),
            Some(times_body(false)),
        );
        for i in 0..50 {
            w.tick(Some(&hex), true, t + i * 60, None);
        }
        assert!(!w.usage.as_ref().unwrap().minutes_today(end).is_empty());
        // STATUS carries the chargeable journal for the pooled budget.
        let chargeable = w.usage.as_ref().unwrap().chargeable_minutes_today(end);
        assert!(!chargeable.is_empty());
        let st = w.build_status(end as u64).expect("status");
        assert_eq!(st.chargeable_minutes_today, Some(chargeable.to_b64url()));
    }

    #[test]
    fn a_spent_budget_outside_every_window_burns_one_pool_not_two() {
        let (mut w, hex) = warden(
            "single-burn",
            json!([{ "start": "16:00", "end": "17:00" }]),
            Some(times_body(false)),
        );
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 5, "weekStart": "mon", "issuedAt": 1
            }),
        );
        // Spend the 5 minutes inside the 16:00-17:00 window.
        let t = T0 - 75 * 60; // 16:45
        w.tick(Some(&hex), true, t, None);
        w.tick(Some(&hex), true, t + 290, None);
        w.tick(Some(&hex), true, t + 590, None);
        // 17:30: the window has closed and the budget is spent. Top up both
        // Free's schedule pool and Learning time's pool.
        let now = T0 - 30 * 60;
        assert!(locked(&w.tick(Some(&hex), true, now, None)));
        {
            let e = w.extension.as_mut().unwrap();
            assert!(e.apply(now, "s1", 10, charter_schedule::Dimension::Schedule));
            assert!(e.apply_time(now, "t1", 30, "learning"));
        }
        let d = w.tick(Some(&hex), true, now + 60, None);
        assert_eq!(d[0].active_time.as_deref(), Some("learning"));
        let e = w.extension.as_ref().unwrap();
        assert_eq!(
            e.schedule_extra_secs(now + 60),
            600,
            "Free's pool is untouched while the named pool runs the device"
        );
        assert_eq!(e.time_extra_secs(now + 60, "learning"), 1800 - 60);
    }

    #[test]
    fn budget_exhaustion_never_locks_a_non_counting_time() {
        let (mut w, hex) = warden("exempt", carved(), Some(times_body(false)));
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 1, "weekStart": "mon", "issuedAt": 1
            }),
        );
        // Spend the budget in the Free part of the window...
        let t = T0 - 85 * 60; // 16:35
        w.tick(Some(&hex), true, t, None);
        w.tick(Some(&hex), true, t + 60, None);
        let d = w.tick(Some(&hex), true, t + 120, None);
        assert!(locked(&d), "spent in Free time");
        // ...and Learning time still runs.
        let d = w.tick(Some(&hex), true, T0 - 30 * 60, None);
        assert!(!locked(&d));
        assert_eq!(d[0].active_time.as_deref(), Some("learning"));
    }

    #[test]
    fn the_app_policy_is_composed_over_the_running_time() {
        let (mut w, hex) = warden("apps", carved(), Some(times_body(false)));
        put(
            &w,
            &hex,
            ClauseKind::Apps,
            json!({
                "v": 1, "posture": "blocklist", "blocked": ["com.game", "com.other"], "issuedAt": 1
            }),
        );
        w.set_default_browser("com.browser");
        let now = T0 - 30 * 60;
        w.tick(Some(&hex), true, now, None);

        // Learning time (onlyThese): only these, plus the implied browser
        // because the time lists sites.
        let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
        assert_eq!(p["posture"], "allowlist");
        let allowed: Vec<&str> = p["allowed"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(allowed, ["com.khan.app", "com.browser"]);

        // Free time: Free's own policy, untouched.
        let free = T0 - 90 * 60;
        let p: serde_json::Value = serde_json::from_str(&w.app_policy(free).unwrap()).unwrap();
        assert_eq!(p["posture"], "blocklist");
        assert_eq!(p["blocked"], json!(["com.game", "com.other"]));

        // Unknown default browser: nothing is added (the sites are simply
        // unreachable; no browser is guessed).
        w.set_default_browser("");
        let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
        assert_eq!(p["allowed"], json!(["com.khan.app"]));
    }

    #[test]
    fn the_implied_browser_is_never_one_free_time_denies() {
        let browser = "org.example.browser";
        let allowed_in = |w: &Warden, now: i64| -> bool {
            let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
            p["allowed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == browser)
        };
        let now = T0 - 30 * 60; // Learning time: onlyThese, lists sites
        let cases = [
            // (Free's apps clause, expected implied)
            (
                json!({"v": 1, "posture": "blocklist", "blocked": [browser], "issuedAt": 1}),
                false,
            ),
            (
                json!({"v": 1, "posture": "blocklist", "blocked": ["com.game"], "issuedAt": 1}),
                true,
            ),
            (
                json!({"v": 1, "posture": "allowlist", "allowed": ["com.other"], "issuedAt": 1}),
                false,
            ),
            (
                json!({"v": 1, "posture": "allowlist", "allowed": [browser], "issuedAt": 1}),
                true,
            ),
            (
                json!({"v": 1, "posture": "blocklist", "hidden": [browser], "issuedAt": 1}),
                false,
            ),
        ];
        for (i, (free, expected)) in cases.into_iter().enumerate() {
            let (mut w, hex) = warden(&format!("browser-{i}"), carved(), Some(times_body(false)));
            put(&w, &hex, ClauseKind::Apps, free.clone());
            w.set_default_browser(browser);
            w.tick(Some(&hex), true, now, None);
            assert_eq!(allowed_in(&w, now), expected, "{free}");
            // Only-these still runs the time's own apps either way.
            let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
            assert!(p["allowed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "com.khan.app"));
        }
        // No Free apps clause at all restricts nothing, so the browser is implied.
        let (mut w, hex) = warden("browser-none", carved(), Some(times_body(false)));
        w.set_default_browser(browser);
        w.tick(Some(&hex), true, now, None);
        assert!(allowed_in(&w, now));
    }

    #[test]
    fn an_unreadable_clause_store_is_an_error_never_free_time() {
        let (mut w, hex) = warden("apps-unreadable", carved(), Some(times_body(false)));
        let now = T0 - 30 * 60;
        w.tick(Some(&hex), true, now, None);
        assert!(w.app_policy(now).is_ok());
        // Break the store: a clause file that is a directory cannot be read.
        let dir = w.base.join("children").join(&hex).join("clauses");
        let broken = dir.join(format!("{}.json", ClauseKind::Times.store_key()));
        std::fs::remove_file(&broken).unwrap();
        std::fs::create_dir(&broken).unwrap();
        assert!(
            w.app_policy(now).is_err(),
            "Kotlin keeps what it last applied; it is never handed Free's clause alone"
        );
        // The web plan fails CLOSED too.
        let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan_at(now)).unwrap();
        assert_eq!(v["plan"]["mode"], "locked", "{v}");
    }

    #[test]
    fn an_only_these_time_allowlists_even_with_no_free_apps_clause() {
        let (mut w, hex) = warden("apps-none", carved(), Some(times_body(false)));
        let now = T0 - 30 * 60;
        w.tick(Some(&hex), true, now, None);
        // No apps clause in Free time used to read as "no policy" (""), which
        // would have left every app running inside a time that promised only
        // these.
        let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
        assert_eq!(p["posture"], "allowlist");
        assert_eq!(
            w.app_policy(T0 - 90 * 60).unwrap(),
            "",
            "Free time with none: unchanged"
        );
    }

    #[test]
    fn an_everything_except_time_moves_the_bans_both_ways() {
        let (mut w, hex) = warden(
            "apps-except",
            json!([{ "start": "16:00", "end": "17:00", "time": "reading" }]),
            Some(times_body(false)),
        );
        put(
            &w,
            &hex,
            ClauseKind::Apps,
            json!({
                "v": 1, "posture": "blocklist", "blocked": ["com.game"], "issuedAt": 1
            }),
        );
        let now = T0 - 90 * 60;
        w.tick(Some(&hex), true, now, None);
        let p: serde_json::Value = serde_json::from_str(&w.app_policy(now).unwrap()).unwrap();
        assert_eq!(
            p["blocked"],
            json!(["com.video"]),
            "game un-banned, video banned"
        );
    }

    #[test]
    fn the_dns_allowlist_is_the_union_of_every_sites_domains() {
        let (mut w, hex) = warden("dns", carved(), Some(times_body(false)));
        let now = T0 - 30 * 60;
        w.tick(Some(&hex), true, now, None);
        let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan_at(now)).unwrap();
        assert_eq!(v["plan"]["mode"], "allowlist", "{v}");
        let allow: Vec<&str> = v["plan"]["allowDomains"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        for d in ["khanacademy.org", "kastatic.org"] {
            assert!(allow.contains(&d), "{d} missing from {allow:?}");
        }
        // Free time with no content clause: no web constraint.
        let v: serde_json::Value = serde_json::from_str(&w.web_dns_plan_at(T0 - 90 * 60)).unwrap();
        assert_eq!(v["plan"]["mode"], "unrestricted", "{v}");
    }

    #[test]
    fn the_ten_minute_warning_names_the_time_and_what_follows() {
        let (mut w, hex) = warden("warn", carved(), Some(times_body(false)));
        let t = T0 - 15 * 60; // 17:45, Learning until 18:00
        w.tick(Some(&hex), true, t, None);
        let d = w.tick(Some(&hex), true, t + 5 * 60 + 30, None); // 17:50:30
        let warn = d[0]
            .effects
            .iter()
            .find_map(|e| match e {
                dto::Effect::Warn { level, time, then } => {
                    Some((level.clone(), time.clone(), then.clone()))
                }
                _ => None,
            })
            .expect("a warning");
        assert_eq!(warn.0, "ten");
        assert_eq!(warn.1.as_deref(), Some("Learning time"));
        assert_eq!(warn.2.as_deref(), Some("Free time"));

        // A ward that uses no times gets a payload with neither key.
        let (mut w, hex) = warden(
            "warn-classic",
            json!([{ "start": "16:00", "end": "18:00" }]),
            None,
        );
        w.tick(Some(&hex), true, T0 - 15 * 60, None);
        let d = w.tick(Some(&hex), true, T0 - 9 * 60, None);
        let json = serde_json::to_value(&d[0].effects).unwrap();
        let warn = json
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "warn")
            .expect("warn");
        assert!(
            warn.get("time").is_none() && warn.get("then").is_none(),
            "{warn}"
        );
    }
}

/// `alwaysavailable` applies in every time (docs/times-design.md model item 4
/// and the fail-safe table): outside a window, inside an `onlyThese` or
/// `everythingExcept` time and in a typed-gift run, a named app stays
/// runnable, bounded by what Free time itself would run. Only a stand-down
/// takes it away. The matrix test prints what each seam the lock screen and
/// the reconcile read answers; the assertions pin the promise.
#[cfg(test)]
mod always_available_in_times {
    use super::*;
    use charter_proto::ClauseKind;
    use serde_json::json;

    // Mon 2026-06-29, Europe/London (BST): T0 is 18:00 local.
    const T0: i64 = 1_782_752_400;
    const POD: &str = "de.danoeh.antennapod";

    fn put(w: &Warden, hex: &str, kind: ClauseKind, body: serde_json::Value) {
        w.child_clauses
            .put_child_clause(hex, kind.store_key(), 1, &body.to_string())
            .expect("stored");
    }

    /// The renamed Learning template: `onlyThese`, id still `learning`.
    fn project(apps: serde_json::Value) -> serde_json::Value {
        json!({
            "v": 1, "issuedAt": 1,
            "times": [{ "id": "learning", "label": "Project", "posture": "onlyThese",
                        "apps": apps }]
        })
    }

    fn phone(
        tag: &str,
        windows: serde_json::Value,
        times: Option<serde_json::Value>,
        apps: Option<serde_json::Value>,
    ) -> (Warden, String) {
        let base =
            std::env::temp_dir().join(format!("charter-aa-times-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).expect("warden");
        let subject = charter_primitives::PubKey::from_bytes([0x44; 32]);
        w.subject = Some(subject);
        let hex = subject.to_hex();
        put(
            &w,
            &hex,
            ClauseKind::Schedule,
            json!({ "v": 1, "tz": "Europe/London", "weekly": { "mon": windows }, "issuedAt": 1 }),
        );
        put(
            &w,
            &hex,
            ClauseKind::AlwaysAvailable,
            json!({ "v": 1, "issuedAt": 1, "apps": [{ "pkg": POD }] }),
        );
        if let Some(t) = times {
            put(&w, &hex, ClauseKind::Times, t);
        }
        if let Some(a) = apps {
            put(&w, &hex, ClauseKind::Apps, a);
        }
        (w, hex)
    }

    /// What the ward's two consumers would do with `POD` at `now`, computed the
    /// way `appSuspendSet` / `openRowEntries` compute it from the same answers.
    struct Seen {
        locked: bool,
        tick_reason: String,
        shade_reason: String,
        active_time: Option<String>,
        posture: String,
        open: Vec<String>,
        /// `appSuspendSet`: lock posture minus exemptions, plus standing.
        suspended: bool,
        /// `openRowEntries`: would the shade paint a button (when locked)?
        open_row: bool,
        /// In the policy's `hidden` list: gone from the launcher.
        hidden: bool,
        /// Suspended by a per-app rule or a spent bucket (unioned on top).
        rule_or_bucket: bool,
    }

    impl Seen {
        /// What the ward can actually open: not suspended, not hidden.
        fn runnable(&self) -> bool {
            !self.suspended && !self.hidden
        }
    }

    fn see(w: &mut Warden, hex: &str, now: i64) -> Seen {
        let d = w.tick(Some(hex), true, now, None);
        let d = &d[0];
        let view: serde_json::Value =
            serde_json::from_str(&w.always_available_view(now as u64, d.locked, &d.reason))
                .unwrap();
        let open: Vec<String> = serde_json::from_value(view["open"].clone()).unwrap();
        let raw = w.app_policy(now).expect("app policy reads");
        let hidden = !raw.is_empty()
            && serde_json::from_str::<serde_json::Value>(&raw).unwrap()["hidden"]
                .as_array()
                .is_some_and(|a| a.iter().any(|h| h == POD));
        let rule_or_bucket = w
            .app_rule_suspensions(now)
            .unwrap()
            .iter()
            .chain(w.bucket_suspensions(now).unwrap().iter())
            .any(|p| p == POD);
        let (posture, allowed, blocked) = if raw.is_empty() {
            (String::new(), Vec::new(), Vec::new())
        } else {
            let p: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let list = |k: &str| -> Vec<String> {
                p[k].as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            (
                p["posture"].as_str().unwrap_or("").to_string(),
                list("allowed"),
                list("blocked"),
            )
        };
        let pod = POD.to_string();
        let standing = if posture == "allowlist" {
            !allowed.contains(&pod)
        } else {
            blocked.contains(&pod)
        };
        let exempt = open.contains(&pod);
        let shade = w.lock_info(now);
        let shade_view: serde_json::Value =
            serde_json::from_str(&w.always_available_view(now as u64, true, &shade.reason))
                .unwrap();
        let shade_open: Vec<String> = serde_json::from_value(shade_view["open"].clone()).unwrap();
        Seen {
            locked: d.locked,
            tick_reason: d.reason.clone(),
            shade_reason: shade.reason,
            active_time: d.active_time.clone(),
            posture,
            suspended: (d.locked && !exempt) || standing || rule_or_bucket,
            hidden,
            rule_or_bucket,
            open_row: shade_open.contains(&pod) && !standing,
            open,
        }
    }

    fn line(name: &str, s: &Seen) -> String {
        format!(
            "{name:<44} locked={:<5} tick={:<8} shade={:<8} time={:<9} posture={:<9} open={:<5} suspended={:<5} openRow={}",
            s.locked,
            s.tick_reason,
            s.shade_reason,
            s.active_time.as_deref().unwrap_or("-"),
            s.posture,
            !s.open.is_empty(),
            s.suspended,
            s.open_row
        )
    }

    /// Every candidate from the report, printed with `--nocapture`. The locked
    /// rows are pinned: outside a window the exemption must survive.
    #[test]
    fn matrix_of_locked_states_keeps_the_exemption() {
        let untagged = json!([{ "start": "16:00", "end": "17:00" }]);
        let tagged = json!([
            { "start": "16:00", "end": "17:00" },
            { "start": "17:00", "end": "17:30", "time": "learning" }
        ]);
        let only_tagged = json!([{ "start": "16:00", "end": "17:00", "time": "learning" }]);
        let unknown_now = json!([{ "start": "17:00", "end": "19:00", "time": "learning" }]);
        let later = T0 + 30 * 60; // 18:30, outside every window above
        let cases: Vec<(&str, serde_json::Value, Option<serde_json::Value>, i64)> = vec![
            ("no times, closed", untagged.clone(), None, later),
            (
                "times clause, no tagged window on phone",
                untagged.clone(),
                Some(project(json!([]))),
                later,
            ),
            (
                "tagged window, outside it",
                tagged.clone(),
                Some(project(json!(["com.khan.app"]))),
                later,
            ),
            (
                "only a tagged window, outside it",
                only_tagged,
                Some(project(json!(["com.khan.app"]))),
                later,
            ),
            (
                "tagged window now, times clause absent",
                unknown_now.clone(),
                None,
                T0,
            ),
            (
                "tagged window now, times clause unparseable",
                unknown_now,
                Some(json!({ "v": 99, "times": [], "issuedAt": 1 })),
                T0,
            ),
        ];
        let mut out = Vec::new();
        for (i, (name, windows, times, now)) in cases.into_iter().enumerate() {
            let (mut w, hex) = phone(&format!("locked{i}"), windows, times, None);
            let s = see(&mut w, &hex, now);
            println!("{}", line(name, &s));
            out.push((name, s));
        }
        for (name, s) in &out {
            assert!(s.locked, "{name}: expected a lock");
            assert_eq!(s.tick_reason, "schedule", "{name}");
            assert_eq!(s.shade_reason, "schedule", "{name}");
            assert!(!s.suspended, "{name}: reconcile suspends the exempt app");
            assert!(s.open_row, "{name}: the shade paints no Open row");
        }
    }

    /// A budget lock while a Project definition exists, and a dormant schedule.
    #[test]
    fn budget_and_dormant_locks_keep_the_exemption() {
        // Dormant: `paused` locks as "schedule".
        let (mut w, hex) = phone(
            "dormant",
            json!([{ "start": "16:00", "end": "17:00" }]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        put(
            &w,
            &hex,
            ClauseKind::Schedule,
            json!({ "v": 1, "tz": "Europe/London", "weekly": {}, "paused": true, "issuedAt": 2 }),
        );
        let s = see(&mut w, &hex, T0);
        println!("{}", line("dormant + times clause", &s));
        assert!(s.locked && s.open_row && !s.suspended);

        // Budget: spent inside a Free window, with a Project definition present.
        let (mut w, hex) = phone(
            "budget",
            json!([{ "start": "16:00", "end": "19:00" }]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        put(
            &w,
            &hex,
            ClauseKind::Budget,
            json!({
                "v": 1, "tz": "Europe/London", "dailyMinutes": 5, "weekStart": "mon", "issuedAt": 1
            }),
        );
        let t = T0 - 30 * 60;
        w.tick(Some(&hex), true, t, None);
        w.tick(Some(&hex), true, t + 290, None);
        w.tick(Some(&hex), true, t + 590, None);
        let s = see(&mut w, &hex, t + 600);
        println!("{}", line("budget spent + times clause", &s));
        assert_eq!(s.tick_reason, "budget");
        assert!(s.locked && s.open_row && !s.suspended);
    }

    /// A stand-down as the guardian's "Stop now" signs it: to end of the ward's
    /// day, a minute's grace. T0 is 18:00 BST, so midnight is T0 + 6 h.
    fn stop_now(w: &Warden, hex: &str) {
        w.child_clauses
            .put_child_clause(
                hex,
                ClauseKind::StandDown.store_key(),
                T0 as u64,
                &json!({
                    "v": 1, "issuedAt": T0, "id": "stop-1",
                    "expiresAt": T0 + 6 * 3600, "graceSecs": 60
                })
                .to_string(),
            )
            .expect("stored");
    }

    /// The "Stop now" candidate on a phone that was ALREADY locked outside its
    /// hours: the exemption goes when the grace ends, the shade reads
    /// `standdown` (no Ask, no Open row) and it all comes back at the ward's
    /// midnight with no message from anyone. Run with and without a `times`
    /// clause: the outcome does not depend on times.
    #[test]
    fn stop_now_takes_the_exemption_until_midnight_with_or_without_times() {
        for (tag, times) in [
            ("sd-no-times", None),
            ("sd-times", Some(project(json!(["com.khan.app"])))),
        ] {
            let (mut w, hex) = phone(
                tag,
                json!([{ "start": "16:00", "end": "17:00" }]),
                times,
                None,
            );
            let before = see(&mut w, &hex, T0);
            println!("{}", line(&format!("{tag}: before Stop now"), &before));
            assert!(before.open_row && !before.suspended);

            stop_now(&w, &hex);
            let grace = see(&mut w, &hex, T0 + 10);
            println!("{}", line(&format!("{tag}: in the grace"), &grace));
            assert_eq!(grace.tick_reason, "schedule");
            assert!(grace.open_row && !grace.suspended);

            let stopped = see(&mut w, &hex, T0 + 71);
            println!("{}", line(&format!("{tag}: grace over"), &stopped));
            assert_eq!(stopped.tick_reason, "standdown");
            assert_eq!(stopped.shade_reason, "standdown");
            assert!(stopped.suspended, "the stand-down must take the app");
            assert!(!stopped.open_row, "the stand-down must take the row");
            assert_eq!(w.lock_info(T0 + 71).title, "That's it for today");

            let late = see(&mut w, &hex, T0 + 6 * 3600 - 1);
            assert_eq!(late.tick_reason, "standdown", "23:59:59 still stands");

            let midnight = see(&mut w, &hex, T0 + 6 * 3600);
            println!("{}", line(&format!("{tag}: midnight"), &midnight));
            assert_eq!(midnight.tick_reason, "schedule", "lapsed on the device");
            assert!(midnight.open_row && !midnight.suspended);
        }
    }

    /// "Stop now" pressed inside a Free window, the laptop-session case seen
    /// from the phone: an unlocked phone locks and its exempt app goes too.
    #[test]
    fn stop_now_locks_a_phone_that_was_inside_its_hours() {
        let (mut w, hex) = phone(
            "sd-free",
            json!([{ "start": "16:00", "end": "23:00" }]),
            None,
            None,
        );
        let open = see(&mut w, &hex, T0);
        assert!(!open.locked, "inside the Free window");
        stop_now(&w, &hex);
        see(&mut w, &hex, T0 + 10);
        let stopped = see(&mut w, &hex, T0 + 71);
        println!("{}", line("Free window, Stop now, grace over", &stopped));
        assert!(stopped.locked);
        assert_eq!(stopped.tick_reason, "standdown");
        assert!(stopped.suspended && !stopped.open_row);
    }

    /// Saving a time through the real signed ingest (times, then the schedule
    /// at the same `issuedAt`, as the guardian sends them) leaves a clause
    /// stored months earlier untouched.
    #[test]
    fn ingesting_a_time_does_not_disturb_the_stored_clause() {
        use charter_verify::test_support::{ClauseBuilder, TestGuardian};
        let base =
            std::env::temp_dir().join(format!("charter-aa-times-{}-ingest", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let guardian = TestGuardian::new();
        let ward = TestGuardian::from_seed(0x44);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 1).unwrap();
        w.set_pairing(&guardian.pubkey().to_hex(), &ward.pubkey().to_hex())
            .unwrap();
        let hex = ward.pubkey().to_hex();
        let send = |w: &mut Warden, kind: ClauseKind, at: u64, body: serde_json::Value| {
            let ev = ClauseBuilder {
                kind,
                issued_at: at,
                body: json!({}),
                created_at: at,
                subject: None,
            }
            .subject(ward.pubkey())
            .body(body)
            .build(&guardian);
            let res = w.ingest_clause(&serde_json::to_string(&ev).unwrap(), at);
            assert!(res.accepted, "{kind:?} rejected: {}", res.reason);
        };
        send(
            &mut w,
            ClauseKind::AlwaysAvailable,
            1,
            json!({ "v": 1, "issuedAt": 1, "apps": [{ "pkg": POD }] }),
        );
        let mut body = project(json!(["com.khan.app"]));
        body["issuedAt"] = json!(2);
        send(&mut w, ClauseKind::Times, 2, body);
        send(
            &mut w,
            ClauseKind::Schedule,
            2,
            json!({ "v": 1, "tz": "Europe/London", "issuedAt": 2, "weekly": { "mon": [
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "17:30", "time": "learning" }
            ] } }),
        );
        let s = see(&mut w, &hex, T0 + 30 * 60);
        println!("{}", line("real ingest, outside the window", &s));
        assert!(
            s.locked && s.open_row && !s.suspended,
            "{}",
            line("ingest", &s)
        );
    }

    /// The design's promise: "`alwaysavailable` applies unchanged in every
    /// time." A phone inside its `onlyThese` Project window is unlocked, so the
    /// exemption answers empty, and the composed allowlist suspends the app.
    #[test]
    fn an_always_available_app_stays_runnable_inside_an_only_these_time() {
        let (mut w, hex) = phone(
            "inside",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        let s = see(&mut w, &hex, T0 - 30 * 60); // 17:30, inside Project
        println!("{}", line("inside onlyThese Project window", &s));
        assert!(!s.locked, "the phone is unlocked in its Project window");
        assert_eq!(s.active_time.as_deref(), Some("learning"));
        assert!(
            !s.suspended,
            "{POD} is suspended inside the time: posture={} open={:?}",
            s.posture, s.open
        );
    }

    /// The same promise for minutes a typed gift bought outside any window.
    #[test]
    fn an_always_available_app_stays_runnable_in_a_named_pool_run() {
        let (mut w, hex) = phone(
            "pool",
            json!([{ "start": "16:00", "end": "17:00" }]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        let now = T0;
        w.tick(Some(&hex), true, now, None);
        w.extension
            .as_mut()
            .expect("ledger")
            .apply_time(now, "g1", 30, "learning");
        let s = see(&mut w, &hex, now + 1);
        println!("{}", line("named pool run of Project", &s));
        assert_eq!(s.active_time.as_deref(), Some("learning"));
        assert!(
            !s.suspended,
            "{POD} is suspended in a pool-run time: posture={} open={:?}",
            s.posture, s.open
        );
    }

    /// A stand-down issued while the phone is inside its `onlyThese` window:
    /// once the grace is over the phone locks and the app goes with it, by
    /// design (`clause.rs`, `spec/contract.md`). The always-available keeping
    /// is for times, not for a guardian saying stop.
    #[test]
    fn a_stand_down_still_suspends_it_inside_a_time() {
        let (mut w, hex) = phone(
            "sd-inside",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        let now = T0 - 30 * 60; // 17:30, inside Project
        let before = see(&mut w, &hex, now);
        assert!(!before.locked && !before.suspended, "runnable before");
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::StandDown.store_key(),
                now as u64,
                &json!({
                    "v": 1, "issuedAt": now, "id": "stop-2",
                    "expiresAt": T0 + 6 * 3600, "graceSecs": 60
                })
                .to_string(),
            )
            .expect("stored");
        let grace = see(&mut w, &hex, now + 10);
        assert!(!grace.suspended, "the grace minute still runs it");
        let stopped = see(&mut w, &hex, now + 71);
        println!("{}", line("onlyThese Project, grace over", &stopped));
        assert!(stopped.locked);
        assert_eq!(stopped.tick_reason, "standdown");
        assert!(stopped.suspended, "the stand-down must take the app");
        assert!(!stopped.open_row, "and its Open row");
        // Not through the lock term alone: the app is in none of the sets that
        // would keep it runnable. No exemption at the lock, and the composed
        // policy runs no named time to add it to.
        assert!(
            stopped.open.is_empty(),
            "no lock exemption: {:?}",
            stopped.open
        );
        assert!(
            stopped.active_time.is_none(),
            "a stand-down runs no named time"
        );
        assert!(!stopped.runnable());
        let policy = w.app_policy(now + 71).unwrap();
        assert!(
            policy.is_empty()
                || !serde_json::from_str::<serde_json::Value>(&policy).unwrap()["allowed"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|p| p == POD)),
            "the composed policy must not name it: {policy}"
        );
        assert!(w
            .always_available_view((now + 71) as u64, true, "standdown")
            .contains(r#""open":[]"#));
    }

    /// `everythingExcept` whose own `blockApps` names the app: the time cannot
    /// override the clause, so the app stays runnable.
    #[test]
    fn an_everything_except_time_cannot_block_it() {
        let (mut w, hex) = phone(
            "except",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "gaming" }
            ]),
            Some(json!({
                "v": 1, "issuedAt": 1,
                "times": [{ "id": "gaming", "label": "Gaming", "posture": "everythingExcept",
                            "blockApps": [POD, "com.other.app"] }]
            })),
            None,
        );
        let s = see(&mut w, &hex, T0 - 30 * 60);
        assert_eq!(s.active_time.as_deref(), Some("gaming"));
        assert!(
            !s.suspended,
            "blocked by the time only: posture={}",
            s.posture
        );
        let policy: serde_json::Value =
            serde_json::from_str(&w.app_policy(T0 - 30 * 60).unwrap()).unwrap();
        let blocked = policy["blocked"].as_array().unwrap();
        assert!(blocked.iter().any(|b| b == "com.other.app"), "others stay");
        assert!(!blocked.iter().any(|b| b == POD));
    }

    /// The keeping reaches no further than Free time itself: an app Free time
    /// blocks outright (or leaves off its allowlist) stays suspended inside a
    /// time.
    #[test]
    fn free_times_own_block_still_wins_inside_a_time() {
        let windows = json!([
            { "start": "16:00", "end": "17:00" },
            { "start": "17:00", "end": "19:00", "time": "learning" }
        ]);
        let now = T0 - 30 * 60;
        for (tag, apps) in [
            (
                "blocked",
                json!({ "v": 1, "issuedAt": 1, "posture": "blocklist", "blocked": [POD] }),
            ),
            (
                "unlisted",
                json!({ "v": 1, "issuedAt": 1, "posture": "allowlist", "allowed": ["com.x"] }),
            ),
        ] {
            let (mut w, hex) = phone(
                &format!("free-{tag}"),
                windows.clone(),
                Some(project(json!(["com.khan.app"]))),
                Some(apps),
            );
            let s = see(&mut w, &hex, now);
            assert_eq!(s.active_time.as_deref(), Some("learning"), "{tag}");
            assert!(s.suspended, "{tag}: Free time's own block must still win");
        }
    }

    /// An expired entry is inert inside a time as it is at a lock.
    #[test]
    fn an_expired_entry_is_not_kept_inside_a_time() {
        let (mut w, hex) = phone(
            "expired",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        let now = T0 - 30 * 60;
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::AlwaysAvailable.store_key(),
                2,
                &json!({ "v": 1, "issuedAt": 2,
                         "apps": [{ "pkg": POD, "untilUnix": now - 1 }] })
                .to_string(),
            )
            .expect("stored");
        let s = see(&mut w, &hex, now);
        assert!(s.suspended, "an expired entry must not keep the app");
    }

    /// The home line for an `onlyThese` time names the kept app.
    #[test]
    fn the_home_line_names_the_kept_app() {
        let (mut w, hex) = phone(
            "home",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        let now = T0 - 30 * 60;
        w.set_installed_apps(
            r#"[{"pkg":"com.khan.app","label":"Khan"},{"pkg":"de.danoeh.antennapod","label":"AntennaPod"}]"#,
        );
        w.tick(Some(&hex), true, now, None);
        let home: serde_json::Value = serde_json::from_str(&w.schedule_view(now)).unwrap();
        let allowed = home["allowed"].as_array().expect("allowed line");
        assert!(allowed.iter().any(|a| a == "Khan"), "{home}");
        assert!(allowed.iter().any(|a| a == "AntennaPod"), "{home}");
    }

    /// The line names only what will really run: no raw package id for an app
    /// this phone does not have, nothing a per-app rule blocks, nothing whose
    /// bucket is spent.
    #[test]
    fn the_home_line_names_only_what_will_run() {
        let windows = json!([
            { "start": "16:00", "end": "17:00" },
            { "start": "17:00", "end": "19:00", "time": "learning" }
        ]);
        let now = T0 - 30 * 60;
        let installed = r#"[{"pkg":"com.khan.app","label":"Khan"},{"pkg":"de.danoeh.antennapod","label":"AntennaPod"}]"#;
        let line = |w: &Warden| -> Vec<String> {
            let home: serde_json::Value = serde_json::from_str(&w.schedule_view(now)).unwrap();
            home["allowed"]
                .as_array()
                .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
                .unwrap_or_default()
        };

        // Not installed: left off rather than shown as a package id.
        let (mut w, hex) = phone(
            "home-uninstalled",
            windows.clone(),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        w.set_installed_apps(r#"[{"pkg":"com.khan.app","label":"Khan"}]"#);
        w.tick(Some(&hex), true, now, None);
        assert_eq!(line(&w), vec!["Khan".to_string()]);

        // Blocked by a per-app rule: left off, as is the time's own app.
        let (mut w, hex) = phone(
            "home-rule",
            windows.clone(),
            Some(project(json!(["com.khan.app"]))),
            None,
        );
        w.set_installed_apps(installed);
        put(
            &w,
            &hex,
            ClauseKind::AppRules,
            json!({ "v": 1, "issuedAt": 1, "rules": [
                { "pkg": POD, "blocked": true },
                { "pkg": "com.khan.app", "blocked": true }
            ] }),
        );
        w.tick(Some(&hex), true, now, None);
        assert!(line(&w).is_empty(), "{:?}", line(&w));
    }

    fn project_phone(tag: &str, apps: Option<serde_json::Value>) -> (Warden, String) {
        phone(
            tag,
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(project(json!(["com.khan.app"]))),
            apps,
        )
    }

    /// A Free `apps` clause that is stored but cannot be used says nothing
    /// about what Free time blocks or hides, so nothing is implied runnable.
    #[test]
    fn an_unusable_free_clause_keeps_no_always_available_app_in_a_time() {
        let now = T0 - 30 * 60;
        for (tag, raw) in [
            ("garbage", "{ this is not json".to_string()),
            (
                "future",
                json!({ "v": 99, "issuedAt": 1, "posture": "blocklist", "blocked": [] })
                    .to_string(),
            ),
        ] {
            let (mut w, hex) = project_phone(&format!("unusable-{tag}"), None);
            w.child_clauses
                .put_child_clause(&hex, ClauseKind::Apps.store_key(), 1, &raw)
                .expect("stored");
            let s = see(&mut w, &hex, now);
            assert_eq!(s.active_time.as_deref(), Some("learning"), "{tag}");
            assert!(
                !s.runnable(),
                "{tag}: kept on the strength of an unknown clause"
            );
        }
    }

    /// The default browser an `onlyThese` time implies is bounded the same way.
    #[test]
    fn an_unusable_free_clause_implies_no_browser_either() {
        let now = T0 - 30 * 60;
        let (mut w, hex) = phone(
            "unusable-browser",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(json!({
                "v": 1, "issuedAt": 1,
                "times": [{ "id": "learning", "label": "Project", "posture": "onlyThese",
                            "apps": ["com.khan.app"],
                            "sites": [{ "id": "khan-academy", "label": "Khan Academy", "kind": "site",
                                        "url": "https://www.khanacademy.org/",
                                        "domains": ["khanacademy.org"] }] }]
            })),
            None,
        );
        w.set_default_browser("org.mozilla.firefox");
        w.child_clauses
            .put_child_clause(&hex, ClauseKind::Apps.store_key(), 1, "{ nope")
            .expect("stored");
        let raw = w.app_policy(now).unwrap();
        assert!(!raw.contains("org.mozilla.firefox"), "{raw}");
        // With no clause stored at all, the browser is implied as before.
        let (w2, _) = phone(
            "absent-browser",
            json!([
                { "start": "16:00", "end": "17:00" },
                { "start": "17:00", "end": "19:00", "time": "learning" }
            ]),
            Some(json!({
                "v": 1, "issuedAt": 1,
                "times": [{ "id": "learning", "label": "Project", "posture": "onlyThese",
                            "apps": ["com.khan.app"],
                            "sites": [{ "id": "khan-academy", "label": "Khan Academy", "kind": "site",
                                        "url": "https://www.khanacademy.org/",
                                        "domains": ["khanacademy.org"] }] }]
            })),
            None,
        );
        let mut w2 = w2;
        w2.set_default_browser("org.mozilla.firefox");
        assert!(w2.app_policy(now).unwrap().contains("org.mozilla.firefox"));
    }

    /// An app Free time hides stays gone inside a time, paused or not.
    #[test]
    fn a_hidden_app_is_not_kept_inside_a_time() {
        let now = T0 - 30 * 60;
        for (tag, apps) in [
            (
                "hidden",
                json!({ "v": 1, "issuedAt": 1, "posture": "blocklist", "hidden": [POD] }),
            ),
            (
                "paused-and-hidden",
                json!({ "v": 1, "issuedAt": 1, "posture": "blocklist", "paused": true,
                        "hidden": [POD] }),
            ),
        ] {
            let (mut w, hex) = project_phone(&format!("hid-{tag}"), Some(apps));
            let s = see(&mut w, &hex, now);
            assert_eq!(s.active_time.as_deref(), Some("learning"), "{tag}");
            assert!(s.hidden, "{tag}: still on the hidden list");
            assert!(!s.runnable(), "{tag}");
        }
    }

    /// `paused` lifts Free time's blocks, so a paused Free time restricts
    /// nothing and the app is kept (the pause is the guardian's own).
    #[test]
    fn a_paused_free_clause_does_not_stop_the_keeping() {
        let now = T0 - 30 * 60;
        let (mut w, hex) = project_phone(
            "paused",
            Some(
                json!({ "v": 1, "issuedAt": 1, "posture": "blocklist", "paused": true,
                         "blocked": [POD] }),
            ),
        );
        let s = see(&mut w, &hex, now);
        assert_eq!(s.active_time.as_deref(), Some("learning"));
        assert!(s.runnable());
    }

    /// A per-app rule that blocks it right now wins over the keeping.
    #[test]
    fn an_apprules_block_still_wins_inside_a_time() {
        let now = T0 - 30 * 60;
        let (mut w, hex) = project_phone("rule", None);
        put(
            &w,
            &hex,
            ClauseKind::AppRules,
            json!({ "v": 1, "issuedAt": 1, "rules": [{ "pkg": POD, "blocked": true }] }),
        );
        let s = see(&mut w, &hex, now);
        assert_eq!(s.active_time.as_deref(), Some("learning"));
        assert!(s.rule_or_bucket && !s.runnable());
    }

    /// An app in a bucket at its cap is suspended on top of the keeping.
    #[test]
    fn a_spent_bucket_still_wins_inside_a_time() {
        let now = T0 - 30 * 60;
        let (mut w, hex) = project_phone("bucket", None);
        put(
            &w,
            &hex,
            ClauseKind::Buckets,
            json!({ "v": 1, "tz": "Europe/London", "issuedAt": 1, "paused": false,
                    "buckets": [{ "id": "pods", "label": "Pods", "apps": [POD],
                                  "dailyMinutes": 1 }] }),
        );
        // Spent in the Free window before: a Project time charges no bucket.
        let free = T0 - 90 * 60;
        w.tick(Some(&hex), true, free, Some(POD));
        w.tick(Some(&hex), true, free + 61, Some(POD));
        let s = see(&mut w, &hex, now);
        assert_eq!(s.active_time.as_deref(), Some("learning"));
        assert!(s.rule_or_bucket, "the bucket is spent");
        assert!(!s.runnable());
    }

    /// PINS CURRENT BEHAVIOUR, NOT A RULING: `listening` has no lock-reason
    /// gate, so a `continue`-mode app that is playing audio is not suspended
    /// under a stand-down while it plays. Whether a stand-down should cut it is
    /// an open decision for the guardian; the Stop now confirmation words it as
    /// "audio already playing may carry on". Change this test with that
    /// decision, not before.
    #[test]
    fn open_question_listening_audio_carries_on_under_a_stand_down() {
        let (mut w, hex) = phone(
            "sd-listening",
            json!([{ "start": "16:00", "end": "23:00" }]),
            None,
            None,
        );
        put(
            &w,
            &hex,
            ClauseKind::Listening,
            json!({ "v": 1, "issuedAt": 1, "mode": "continue", "apps": [POD] }),
        );
        stop_now(&w, &hex);
        see(&mut w, &hex, T0 + 10);
        let stopped = see(&mut w, &hex, T0 + 71);
        assert_eq!(stopped.tick_reason, "standdown");
        let view = w.listening_view((T0 + 71) as u64, true, true);
        assert!(view.contains(POD), "{view}");
    }

    /// The stand-down card says it ends at midnight only where the device
    /// really comes back then: a dormant device stays off until a guardian
    /// opens it.
    #[test]
    fn the_stand_down_card_promises_midnight_only_when_true() {
        let (mut w, hex) = phone(
            "sd-card",
            json!([{ "start": "16:00", "end": "23:00" }]),
            None,
            None,
        );
        stop_now(&w, &hex);
        see(&mut w, &hex, T0 + 10);
        see(&mut w, &hex, T0 + 71);
        let info = w.lock_info(T0 + 71);
        assert_eq!(info.title, "That's it for today");
        assert!(info.come_back.contains("midnight"), "{}", info.come_back);

        // Dormant: wire-paused schedule, as the guardian's "off unless opened".
        w.child_clauses
            .put_child_clause(
                &hex,
                ClauseKind::Schedule.store_key(),
                5,
                &json!({ "v": 1, "tz": "Europe/London", "weekly": {}, "paused": true,
                         "issuedAt": 5 })
                .to_string(),
            )
            .expect("stored");
        see(&mut w, &hex, T0 + 72);
        let info = w.lock_info(T0 + 72);
        assert_eq!(info.title, "That's it for today");
        assert!(!info.come_back.contains("midnight"), "{}", info.come_back);
        assert!(
            info.come_back.contains("Talk to them"),
            "{}",
            info.come_back
        );
    }
}

/// The guardian screen-lock reset on the ward (contract "Screen-lock reset"):
/// the relay path end to end, every refusal, the one-outcome-per-id ring, the
/// floor's survival across a release and a restart, the STATUS fields and
/// their emit trigger, and that the PIN reaches none of the ward's records.
/// The local-link path is in `link_loop_tests`.
#[cfg(test)]
mod screen_lock_tests {
    use super::*;
    use crate::screen_lock::audit_tags;
    use charter_link::AckResult;
    use charter_primitives::kinds::{
        marker_tag, CHARTER_DEVICE_AUDIT, CHARTER_DEVICE_SCREEN_LOCK_RESET,
    };
    use charter_proto::ScreenLockResetResult as R;
    use charter_sys::relay::{Filter, MockRelayTransport, RelayTransport};
    use charter_sys::signer::SeedSigner;
    use charter_transport::nip59::{self, Rumor, WrapRandomness};
    use charter_verify::test_support::{sign_event, TestGuardian};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccc";

    fn guardian_sk() -> [u8; 32] {
        let mut s = [0u8; 32];
        s[31] = 0x11;
        s
    }

    fn wall() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn temp_base(label: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("charter-jni-slr-{}-{}", std::process::id(), label));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// A warden paired ten minutes before `t0` (now), its guardian and machine.
    fn ward(label: &str) -> (Warden, PathBuf, TestGuardian, PubKey, u64) {
        let base = temp_base(label);
        let guardian = TestGuardian::new();
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let t0 = wall();
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            guardian.pubkey().to_hex()
        );
        w.pair(&uri, t0 - 600).unwrap();
        let machine = PubKey::from_hex(&w.machine_pubkey_hex()).unwrap();
        (w, base, guardian, machine, t0)
    }

    /// The one-use key the test guardian seals with.
    const EPHEMERAL: [u8; 32] = [0x5E; 32];

    /// `(epk, newPinSealed)`: `pin` sealed to `to` as the guardian app does,
    /// with NO check on the PIN (a misbehaving guardian could seal anything).
    /// A target that is not a curve point gets a stand-in seal.
    fn seal_to(to: &PubKey, pin: &str) -> (PubKey, String) {
        let epk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&EPHEMERAL).unwrap());
        let sealed = charter_transport::nip44::conversation_key(&EPHEMERAL, to.as_bytes())
            .and_then(|key| {
                charter_transport::nip44::encrypt(&format!("\"{pin}\""), &key, &[0x6F; 32])
            })
            .unwrap_or_else(|_| "AqGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGh".into());
        (epk, sealed)
    }

    fn content_sealed_to(
        id: &str,
        machine: &PubKey,
        issued_at: u64,
        pin: &str,
        to: &PubKey,
    ) -> String {
        let (epk, sealed) = seal_to(to, pin);
        format!(
            "{{\"v\":1,\"id\":\"{id}\",\"machine\":\"{}\",\"issuedAt\":{issued_at},\"epk\":\"{}\",\"newPinSealed\":\"{sealed}\"}}",
            machine.to_hex(),
            epk.to_hex()
        )
    }

    fn reset_content(id: &str, machine: &PubKey, issued_at: u64, pin: &str) -> String {
        content_sealed_to(id, machine, issued_at, pin, machine)
    }

    fn reset(
        signer: &SeedSigner,
        machine: &PubKey,
        id: &str,
        issued_at: u64,
        pin: &str,
    ) -> NostrEvent {
        sign_event(
            signer,
            CHARTER_DEVICE_SCREEN_LOCK_RESET,
            issued_at,
            vec![marker_tag()],
            reset_content(id, machine, issued_at, pin),
        )
    }

    fn wrap(ev: &NostrEvent, machine: &PubKey, seed: u8, at: u64) -> NostrEvent {
        nip59::wrap(
            &Rumor::from_signed_event(ev),
            &guardian_sk(),
            machine.as_bytes(),
            &WrapRandomness {
                ephemeral_secret: [seed; 32],
                seal_nonce: [seed ^ 0x11; 32],
                wrap_nonce: [seed ^ 0x22; 32],
                seal_created_at: at,
                wrap_created_at: at,
            },
        )
        .expect("wrap")
    }

    fn outcomes(w: &Warden, now: u64) -> Vec<(String, String)> {
        w.build_status(now)
            .unwrap()
            .screen_lock_resets
            .unwrap_or_default()
            .into_iter()
            .map(|o| (o.id, o.result))
            .collect()
    }

    fn o(id: &str, result: &str) -> (String, String) {
        (id.to_string(), result.to_string())
    }

    /// The `screenlock.reset` audits still spooled.
    fn spooled(w: &Warden) -> Vec<Vec<Vec<String>>> {
        w.break_glass
            .pending_audits()
            .into_iter()
            .filter(|t| t.iter().any(|kv| kv == &["op", "screenlock.reset"]))
            .collect()
    }

    /// The `screenlock.reset` audits on the relay, opened as the guardian.
    fn published(mock: &MockRelayTransport, guardian: &PubKey, now: u64) -> Vec<Vec<Vec<String>>> {
        let wraps = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(mock.query(
                &[],
                Filter {
                    kinds: vec![charter_primitives::kinds::GIFT_WRAP],
                    p_tags: vec![*guardian],
                    ..Default::default()
                },
            ))
            .unwrap();
        wraps
            .iter()
            .filter_map(|wr| {
                nip59::unwrap_with_author(wr, &guardian_sk(), now, nip59::MAX_JITTER_SECS).ok()
            })
            .map(|(r, _)| r)
            .filter(|r| r.kind == CHARTER_DEVICE_AUDIT)
            .map(|r| r.tags)
            .filter(|t| t.iter().any(|kv| kv == &["op", "screenlock.reset"]))
            .collect()
    }

    fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                files_under(&p, out);
            } else {
                out.push(p);
            }
        }
    }

    fn contains(hay: &[u8], needle: &str) -> bool {
        hay.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    #[test]
    fn a_reset_over_the_relays_is_taken_once_reported_once_and_redelivery_is_a_no_op() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let mock = MockRelayTransport::new();
        mock.inject(wrap(
            &reset(&g.signer, &machine, A, t0, "123456"),
            &machine,
            40,
            t0,
        ));
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));

        let r = poll_once_locked(&lock, t0 + 1);
        assert!(r.polled, "{}", r.reason);
        assert!(
            r.reason.contains("screen-lock resets: 1 applied"),
            "{}",
            r.reason
        );
        assert!(!r.reason.contains("123456"));
        {
            let mut guard = lock.lock().unwrap();
            let w = guard.as_mut().unwrap();
            let taken = w.take_screen_lock_reset();
            let v: serde_json::Value = serde_json::from_str(&taken).unwrap();
            assert_eq!(
                v,
                serde_json::json!({"id": A, "newPin": "123456", "ts": t0})
            );
            assert!(w.take_screen_lock_reset().is_empty(), "taken once");
            assert_eq!(outcomes(w, t0 + 1), vec![o(A, "accepted")]);

            assert_eq!(w.report_screen_lock_reset(A, "applied", t0 + 2), Ok(true));
            assert_eq!(
                w.report_screen_lock_reset(A, "failed", t0 + 3),
                Ok(false),
                "one final outcome per id"
            );
            assert!(w.report_screen_lock_reset(A, "accepted", t0 + 3).is_err());
            assert!(w.report_screen_lock_reset(A, "APPLIED", t0 + 3).is_err());
            assert!(w
                .report_screen_lock_reset("not-an-id", "applied", t0 + 3)
                .is_err());
            assert_eq!(outcomes(w, t0 + 3), vec![o(A, "applied")]);
            assert_eq!(spooled(w), vec![audit_tags(R::Applied, A, t0 + 2)]);
        }

        // Two hours on the relays still serve the wrap: nothing changes, and
        // no second audit is made (the first goes out on this round).
        let r = poll_once_locked(&lock, t0 + 7200);
        assert!(!r.reason.contains("screen-lock"), "{}", r.reason);
        {
            let mut guard = lock.lock().unwrap();
            let w = guard.as_mut().unwrap();
            assert!(w.take_screen_lock_reset().is_empty());
            assert_eq!(outcomes(w, t0 + 7200), vec![o(A, "applied")]);
            assert!(
                spooled(w).is_empty(),
                "published and dropped from the spool"
            );
        }
        let mut expected = vec![marker_tag()];
        expected.extend(audit_tags(R::Applied, A, t0 + 2));
        assert_eq!(
            published(&mock, &g.pubkey(), t0 + 7200),
            vec![expected],
            "exactly one audit, marked as a device event"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn each_refusal_records_what_the_contract_says_and_nothing_more() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let id = |n: u8| format!("{n:032x}");

        // Unauthentic, malformed, misaddressed or void: refused, nothing recorded.
        let attacker = SeedSigner::from_seed(0x99);
        let other_machine = PubKey::from_bytes([0x42; 32]);
        let refused = [
            (
                "wrong signer",
                reset(&attacker, &machine, &id(1), t0, "1234"),
            ),
            (
                "other machine",
                reset(&g.signer, &other_machine, &id(2), t0, "1234"),
            ),
            (
                "short id",
                reset(&g.signer, &machine, &id(3)[..31], t0, "1234"),
            ),
            (
                "uppercase id",
                reset(&g.signer, &machine, &"AB".repeat(16), t0, "1234"),
            ),
            (
                "a plaintext PIN and no seal",
                sign_event(
                    &g.signer,
                    CHARTER_DEVICE_SCREEN_LOCK_RESET,
                    t0,
                    vec![marker_tag()],
                    format!(
                        "{{\"v\":1,\"id\":\"{}\",\"machine\":\"{}\",\"issuedAt\":{t0},\"newPin\":\"1234\"}}",
                        id(4),
                        machine.to_hex()
                    ),
                ),
            ),
            (
                "an empty seal",
                sign_event(
                    &g.signer,
                    CHARTER_DEVICE_SCREEN_LOCK_RESET,
                    t0,
                    vec![marker_tag()],
                    reset_content(&id(5), &machine, t0, "1234").replace(
                        &seal_to(&machine, "1234").1,
                        "",
                    ),
                ),
            ),
            (
                "before the pairing",
                reset(&g.signer, &machine, &id(7), t0 - 601, "1234"),
            ),
        ];
        for (why, ev) in &refused {
            assert_eq!(
                w.absorb_screen_lock_reset(ev, t0),
                AckResult::Refused,
                "{why}"
            );
        }
        assert_eq!(outcomes(&w, t0), vec![], "nothing recorded");
        assert!(spooled(&w).is_empty(), "nothing audited");
        assert!(w.take_screen_lock_reset().is_empty());

        // Stale and too far ahead: authentic, recorded `rejected_time`. (The
        // pairing is moved back so an hour-old reset is not void.)
        w.paired_at = t0 - 7200;
        let stale = reset(&g.signer, &machine, &id(10), t0 - 3601, "1234");
        let ahead = reset(&g.signer, &machine, &id(11), t0 + 301, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&stale, t0), AckResult::Expired);
        assert_eq!(w.absorb_screen_lock_reset(&ahead, t0), AckResult::Expired);
        // Both window edges are inside.
        let oldest = reset(&g.signer, &machine, &id(12), t0 - 3600, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&oldest, t0), AckResult::Applied);
        let newest = reset(&g.signer, &machine, &id(13), t0 + 300, "");
        assert_eq!(w.absorb_screen_lock_reset(&newest, t0), AckResult::Applied);
        // Below or at the floor (now t0 + 300): superseded.
        let replay = reset(&g.signer, &machine, &id(14), t0 + 300, "9999");
        assert_eq!(
            w.absorb_screen_lock_reset(&replay, t0),
            AckResult::Superseded
        );
        let older = reset(&g.signer, &machine, &id(15), t0 - 5, "9999");
        assert_eq!(
            w.absorb_screen_lock_reset(&older, t0),
            AckResult::Superseded
        );
        // Any of them again: already answered.
        for ev in [&stale, &ahead, &oldest, &newest, &replay, &older] {
            assert_eq!(w.absorb_screen_lock_reset(ev, t0 + 1), AckResult::Unchanged);
        }

        assert_eq!(
            outcomes(&w, t0),
            vec![
                o(&id(15), "superseded"),
                o(&id(14), "superseded"),
                o(&id(12), "superseded"),
                o(&id(13), "accepted"),
                o(&id(11), "rejected_time"),
                o(&id(10), "rejected_time"),
            ],
            "the untaken reset 12 was replaced by 13 (recorded as 13 landed)"
        );
        let taken: serde_json::Value = serde_json::from_str(&w.take_screen_lock_reset()).unwrap();
        assert_eq!(taken["id"], id(13));
        assert_eq!(taken["newPin"], "", "removes the screen lock");
        let audited: Vec<(String, String)> = spooled(&w)
            .into_iter()
            .map(|t| (t[2][1].clone(), t[0][1].clone()))
            .collect();
        assert_eq!(
            audited,
            vec![
                (id(10), "rejected_time".to_string()),
                (id(11), "rejected_time".to_string()),
                (id(12), "superseded".to_string()),
                (id(14), "superseded".to_string()),
                (id(15), "superseded".to_string()),
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_ring_and_floor_survive_a_release_and_a_restart_but_the_pending_reset_does_not() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let a = reset(&g.signer, &machine, A, t0, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&a, t0), AckResult::Applied);
        assert_eq!(w.report_screen_lock_reset(A, "applied", t0 + 1), Ok(true));
        let b = reset(&g.signer, &machine, B, t0 + 2, "5678");
        assert_eq!(w.absorb_screen_lock_reset(&b, t0 + 2), AckResult::Applied);

        w.apply_release(t0 + 3);
        assert!(!w.pairing_state().paired);
        assert!(
            w.take_screen_lock_reset().is_empty(),
            "the untaken reset goes"
        );
        assert_eq!(
            w.screen_lock.as_ref().unwrap().ring.len(),
            2,
            "the record stays"
        );
        assert!(base.join("screen-lock/ledger.json").exists());

        // A restart reads the same record back, floor included.
        drop(w);
        let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
        let ledger = w.screen_lock.clone().unwrap();
        assert_eq!(ledger.floor, t0 + 2);
        assert_eq!(
            ledger
                .ring
                .iter()
                .map(|e| (e.id.as_str(), e.result))
                .collect::<Vec<_>>(),
            vec![(B, R::Accepted), (A, R::Applied)]
        );

        // Re-paired to the same guardian: the old resets predate the pairing,
        // and a new one is still held to the floor.
        let uri = format!(
            "bunker://{}?relay=wss://relay.example&kind=charter",
            g.pubkey().to_hex()
        );
        w.pair(&uri, t0 + 1).unwrap();
        assert_eq!(w.absorb_screen_lock_reset(&a, t0 + 3), AckResult::Refused);
        let c_at_floor = reset(&g.signer, &machine, C, t0 + 2, "1111");
        assert_eq!(
            w.absorb_screen_lock_reset(&c_at_floor, t0 + 3),
            AckResult::Superseded
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_unwritable_record_parks_nothing() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        // A plain file where the record's directory belongs: no write lands.
        std::fs::write(base.join("screen-lock"), b"in the way").unwrap();
        let a = reset(&g.signer, &machine, A, t0, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&a, t0), AckResult::Failed);
        assert!(w.take_screen_lock_reset().is_empty(), "not parked");
        assert_eq!(outcomes(&w, t0), vec![], "nothing recorded");
        // Once it can be written, the guardian's resend goes through.
        std::fs::remove_file(base.join("screen-lock")).unwrap();
        assert_eq!(w.absorb_screen_lock_reset(&a, t0 + 1), AckResult::Applied);
        assert!(!w.take_screen_lock_reset().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A platform that refuses the reset token outright (escrow switched off
    /// before Kintrinsic was Device Owner): STATUS says so at once, the
    /// same value on later ticks emits nothing more, and a token the platform
    /// later takes says so at once too.
    #[test]
    fn status_says_at_once_when_the_platform_refuses_reset_tokens() {
        let (mut w, base, _g, _machine, t0) = ward(concat!(module_path!(), line!()));
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock).unwrap();
        let lock = Mutex::new(Some(w));
        let with = |f: &mut dyn FnMut(&mut Warden)| f(lock.lock().unwrap().as_mut().unwrap());
        let last = |lock: &Mutex<Option<Warden>>| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_status_for_tests()
                .cloned()
                .unwrap()
        };

        assert!(poll_once_locked(&lock, t0).status_emitted);
        with(&mut |w| assert!(w.set_screen_lock_state(true, false, true)));
        assert!(poll_once_locked(&lock, t0 + 1).status_emitted);
        assert!(last(&lock)
            .to_json()
            .contains("\"screenLockResetSupported\":true"));

        with(&mut |w| {
            assert!(
                w.set_screen_lock_state(true, false, false),
                "refused ⇒ change"
            )
        });
        assert!(
            poll_once_locked(&lock, t0 + 2).status_emitted,
            "refused ⇒ emit"
        );
        let s = last(&lock);
        assert_eq!(s.screen_lock_reset_supported, Some(false));
        assert_eq!(s.screen_lock_reset_ready, Some(false));
        assert!(s.to_json().contains("\"screenLockResetSupported\":false"));

        // Each retry the platform refuses again: no change, no extra emit.
        for i in 3..6 {
            with(&mut |w| assert!(!w.set_screen_lock_state(true, false, false)));
            assert!(!poll_once_locked(&lock, t0 + i).status_emitted, "throttled");
        }

        with(&mut |w| assert!(w.set_screen_lock_state(true, false, true)));
        assert!(
            poll_once_locked(&lock, t0 + 6).status_emitted,
            "taken ⇒ emit"
        );
        assert_eq!(last(&lock).screen_lock_reset_supported, Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn status_carries_the_screen_lock_and_emits_on_each_change() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let mock = MockRelayTransport::new();
        w.wire_test_relay(mock).unwrap();
        let lock = Mutex::new(Some(w));
        let with = |f: &mut dyn FnMut(&mut Warden)| f(lock.lock().unwrap().as_mut().unwrap());
        let last = |lock: &Mutex<Option<Warden>>| {
            lock.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_status_for_tests()
                .cloned()
                .unwrap()
        };

        assert!(poll_once_locked(&lock, t0).status_emitted);
        let json = last(&lock).to_json();
        for key in [
            "screenLockSecure",
            "screenLockResetReady",
            "screenLockResetSupported",
            "screenLockResets",
        ] {
            assert!(!json.contains(key), "{key} absent until known: {json}");
        }
        assert!(!poll_once_locked(&lock, t0 + 1).status_emitted, "throttled");

        with(&mut |w| assert!(w.set_screen_lock_state(true, false, true)));
        with(&mut |w| assert!(!w.set_screen_lock_state(true, false, true), "no change"));
        assert!(
            poll_once_locked(&lock, t0 + 2).status_emitted,
            "change ⇒ emit"
        );
        let s = last(&lock);
        assert_eq!(s.screen_lock_secure, Some(true));
        assert_eq!(s.screen_lock_reset_ready, Some(false));
        assert_eq!(s.screen_lock_reset_supported, Some(true));
        assert!(!poll_once_locked(&lock, t0 + 3).status_emitted, "throttled");

        with(&mut |w| assert!(w.set_screen_lock_state(true, true, true)));
        assert!(
            poll_once_locked(&lock, t0 + 4).status_emitted,
            "ready ⇒ emit"
        );
        assert_eq!(last(&lock).screen_lock_reset_ready, Some(true));

        // A recorded outcome goes out at once, and so does its final result.
        let a = reset(&g.signer, &machine, A, t0 + 5, "1234");
        with(&mut |w| assert_eq!(w.absorb_screen_lock_reset(&a, t0 + 5), AckResult::Applied));
        assert!(
            poll_once_locked(&lock, t0 + 6).status_emitted,
            "accepted ⇒ emit"
        );
        assert!(last(&lock).to_json().contains(&format!(
            "\"screenLockResets\":[{{\"id\":\"{A}\",\"result\":\"accepted\",\"at\":{}}}]",
            t0 + 5
        )));
        assert!(!poll_once_locked(&lock, t0 + 7).status_emitted, "throttled");
        with(&mut |w| {
            w.take_screen_lock_reset();
            assert_eq!(w.report_screen_lock_reset(A, "not_ready", t0 + 8), Ok(true));
        });
        assert!(
            poll_once_locked(&lock, t0 + 9).status_emitted,
            "result ⇒ emit"
        );
        let resets = last(&lock).screen_lock_resets.unwrap();
        assert_eq!(resets.len(), 1);
        assert_eq!(
            (resets[0].result.as_str(), resets[0].at),
            ("not_ready", t0 + 8)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A seal that will not open with this machine's key, or opens to
    /// something that is not a PIN: authentic, so recorded `failed` (once,
    /// and audited), ACKed `failed`, nothing parked, the pending reset left
    /// alone and the floor unmoved, so a good reset signed in the same second
    /// still goes through.
    #[test]
    fn a_seal_that_will_not_open_or_holds_no_pin_is_recorded_failed_and_moves_no_floor() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let id = |n: u8| format!("{n:032x}");
        let earlier = reset(&g.signer, &machine, &id(1), t0 - 10, "4321");
        assert_eq!(w.absorb_screen_lock_reset(&earlier, t0), AckResult::Applied);
        let floor = w.screen_lock.as_ref().unwrap().floor;
        assert_eq!(floor, t0 - 10);

        let elsewhere = PubKey::from_bytes(charter_crypto::xonly_pubkey(&[0x33; 32]).unwrap());
        let sign = |content: String| {
            sign_event(
                &g.signer,
                CHARTER_DEVICE_SCREEN_LOCK_RESET,
                t0,
                vec![marker_tag()],
                content,
            )
        };
        let bad = [
            sign(content_sealed_to(
                &id(2),
                &machine,
                t0,
                "123456",
                &elsewhere,
            )),
            reset(&g.signer, &machine, &id(3), t0, "123"),
            reset(&g.signer, &machine, &id(4), t0, "12345678901234567"),
            reset(&g.signer, &machine, &id(5), t0, "12a4"),
        ];
        for ev in &bad {
            assert_eq!(w.absorb_screen_lock_reset(ev, t0), AckResult::Failed);
            assert_eq!(
                w.screen_lock.as_ref().unwrap().floor,
                floor,
                "floor unmoved"
            );
        }
        for ev in &bad {
            assert_eq!(w.absorb_screen_lock_reset(ev, t0 + 1), AckResult::Unchanged);
        }
        assert_eq!(
            outcomes(&w, t0),
            vec![
                o(&id(5), "failed"),
                o(&id(4), "failed"),
                o(&id(3), "failed"),
                o(&id(2), "failed"),
                o(&id(1), "accepted"),
            ]
        );
        assert_eq!(
            spooled(&w),
            (2..=5)
                .map(|n| audit_tags(R::Failed, &id(n), t0))
                .collect::<Vec<_>>()
        );
        // The earlier reset is still the one waiting for the platform.
        let taken: serde_json::Value = serde_json::from_str(&w.take_screen_lock_reset()).unwrap();
        assert_eq!(taken["id"], id(1));
        assert_eq!(taken["newPin"], "4321");
        // A good reset signed in the same second as the failures is accepted.
        let good = reset(&g.signer, &machine, &id(6), t0, "135790");
        assert_eq!(w.absorb_screen_lock_reset(&good, t0), AckResult::Applied);
        let taken: serde_json::Value = serde_json::from_str(&w.take_screen_lock_reset()).unwrap();
        assert_eq!(
            taken,
            serde_json::json!({"id": id(6), "newPin": "135790", "ts": t0})
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The hand-written golden vector, whose seals the guardian app's own
    /// NIP-44 library made: a ward holding the vector's machine key applies
    /// every valid one with its PIN, and records `failed` for every seal
    /// failure.
    #[test]
    fn the_golden_vector_opens_on_a_ward_holding_its_machine_key() {
        let doc: serde_json::Value =
            charter_testkit::golden::load_json("screen_lock/screen_lock_reset_vectors.json");
        let keys = &doc["keys"];
        let issued_at = doc["issuedAt"].as_u64().unwrap();
        let ward_for = |name: &str| {
            let base = temp_base(&format!("vector-{name}"));
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(
                base.join("machine.key"),
                keys["machineSecretKey"].as_str().unwrap(),
            )
            .unwrap();
            let guardian = TestGuardian::new();
            let mut w = Warden::init(base.to_str().unwrap(), "enforce", 20).unwrap();
            assert_eq!(w.machine_pubkey_hex(), keys["machine"].as_str().unwrap());
            let uri = format!(
                "bunker://{}?relay=wss://relay.example&kind=charter",
                guardian.pubkey().to_hex()
            );
            w.pair(&uri, issued_at - 600).unwrap();
            (w, base, guardian)
        };
        let signed = |g: &TestGuardian, content: &str| {
            sign_event(
                &g.signer,
                CHARTER_DEVICE_SCREEN_LOCK_RESET,
                issued_at,
                vec![marker_tag()],
                content.to_string(),
            )
        };
        for v in doc["vectors"].as_array().unwrap() {
            let name = v["name"].as_str().unwrap();
            let (mut w, base, g) = ward_for(name);
            let ev = signed(&g, v["content"].as_str().unwrap());
            assert_eq!(
                w.absorb_screen_lock_reset(&ev, issued_at),
                AckResult::Applied,
                "{name}"
            );
            let taken: serde_json::Value =
                serde_json::from_str(&w.take_screen_lock_reset()).unwrap();
            assert_eq!(
                taken,
                serde_json::json!({
                    "id": v["payload"]["id"],
                    "newPin": v["newPin"],
                    "ts": issued_at,
                }),
                "{name}"
            );
            let _ = std::fs::remove_dir_all(&base);
        }
        for f in doc["sealFailures"].as_array().unwrap() {
            let name = f["name"].as_str().unwrap();
            let (mut w, base, g) = ward_for(name);
            let ev = signed(&g, f["content"].as_str().unwrap());
            assert_eq!(
                w.absorb_screen_lock_reset(&ev, issued_at),
                AckResult::Failed,
                "{name}"
            );
            let id = f["payload"]["id"].as_str().unwrap();
            assert_eq!(outcomes(&w, issued_at), vec![o(id, "failed")], "{name}");
            assert!(w.take_screen_lock_reset().is_empty(), "{name}");
            assert_eq!(w.screen_lock.as_ref().unwrap().floor, 0, "{name}");
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    /// A rejected reset whose record will not write is not kept in memory
    /// either (ACK `failed`): were it kept, a restart would forget it and a
    /// later re-delivery could be accepted although the guardian was told it
    /// was turned down. The next delivery decides it afresh.
    #[test]
    fn a_rejected_reset_whose_record_will_not_write_is_not_kept() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        std::fs::write(base.join("screen-lock"), b"in the way").unwrap();
        let ahead = reset(&g.signer, &machine, A, t0 + 301, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&ahead, t0), AckResult::Failed);
        assert_eq!(outcomes(&w, t0), vec![], "nothing kept");
        assert!(spooled(&w).is_empty(), "nothing audited");
        std::fs::remove_file(base.join("screen-lock")).unwrap();
        assert_eq!(w.absorb_screen_lock_reset(&ahead, t0), AckResult::Expired);
        assert_eq!(outcomes(&w, t0), vec![o(A, "rejected_time")]);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A platform result whose write fails is kept in memory (STATUS and the
    /// AUDIT carry it) and written on the next tick, so a restart does not
    /// bring the `accepted` back.
    #[test]
    fn a_platform_result_that_will_not_write_is_written_on_the_next_tick() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let a = reset(&g.signer, &machine, A, t0, "1234");
        assert_eq!(w.absorb_screen_lock_reset(&a, t0), AckResult::Applied);
        assert!(!w.take_screen_lock_reset().is_empty());
        // A directory where the temporary file goes: no write lands.
        let blocker = base.join("screen-lock/ledger.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        assert_eq!(w.report_screen_lock_reset(A, "applied", t0 + 1), Ok(true));
        assert_eq!(outcomes(&w, t0 + 1), vec![o(A, "applied")]);
        assert_eq!(spooled(&w), vec![audit_tags(R::Applied, A, t0 + 1)]);
        let on_disk = || {
            crate::screen_lock::LedgerStore::new(&base)
                .load()
                .unwrap()
                .ring[0]
                .result
        };
        assert_eq!(on_disk(), R::Accepted, "the write did not land");
        w.tick(None, true, (t0 + 2) as i64, None);
        assert_eq!(on_disk(), R::Accepted, "still blocked");
        std::fs::remove_dir(&blocker).unwrap();
        w.tick(None, true, (t0 + 3) as i64, None);
        assert_eq!(on_disk(), R::Applied, "written on the next tick");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R7: a screen-lock outcome that reaches the warden after a release (the
    /// ledger survives it) is not journaled: the phone is unpaired, so the
    /// entry would carry no guardian and go to whoever pairs next. While paired
    /// it is journaled, and stamped with the guardian.
    #[test]
    fn a_screen_lock_outcome_after_a_release_is_not_journaled() {
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let a = reset(&g.signer, &machine, A, t0, "123456");
        assert_eq!(w.absorb_screen_lock_reset(&a, t0), AckResult::Applied);
        assert!(!w.take_screen_lock_reset().is_empty());
        let b = reset(&g.signer, &machine, B, t0 + 1, "123456");
        assert_eq!(w.absorb_screen_lock_reset(&b, t0 + 1), AckResult::Applied);
        assert!(!w.take_screen_lock_reset().is_empty());

        // Paired: journaled, and stamped.
        assert_eq!(w.report_screen_lock_reset(A, "applied", t0 + 2), Ok(true));
        assert_eq!(w.break_glass.entries().len(), 1);
        assert_eq!(
            w.break_glass.entries()[0].guardian,
            Some(g.pubkey().to_hex())
        );

        // The release lands before Kotlin reports B's outcome.
        w.apply_release(t0 + 3);
        assert!(w.guardian_hex().is_none());
        assert_eq!(w.report_screen_lock_reset(B, "applied", t0 + 4), Ok(true));
        assert!(
            !w.journal_audit(crate::breakglass::emergency_call_audit_tags(t0 + 5), "test"),
            "nobody to tell"
        );
        assert!(w.break_glass.entries().is_empty(), "nothing left to leak");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Test PIN 123456 (and a long one no other record could contain by
    /// chance): after a reset is taken, reported and audited, and after
    /// malformed ones are refused, the PIN is in no poll reason, STATUS,
    /// audit, file under the warden's base, or Debug output.
    #[test]
    fn the_pin_reaches_no_record_log_or_status() {
        const LONG: &str = "2718281828459045";
        let (mut w, base, g, machine, t0) = ward(concat!(module_path!(), line!()));
        let mock = MockRelayTransport::new();
        mock.inject(wrap(
            &reset(&g.signer, &machine, A, t0, "123456"),
            &machine,
            40,
            t0,
        ));
        mock.inject(wrap(
            &reset(&g.signer, &machine, B, t0 + 1, LONG),
            &machine,
            50,
            t0,
        ));
        // A seal that opens to 17 digits (recorded `failed`), and a seal of
        // the wrong JSON type (refused).
        mock.inject(wrap(
            &reset(&g.signer, &machine, C, t0 + 2, &format!("{LONG}1")),
            &machine,
            60,
            t0,
        ));
        let mistyped = sign_event(
            &g.signer,
            CHARTER_DEVICE_SCREEN_LOCK_RESET,
            t0 + 3,
            vec![marker_tag()],
            format!(
                "{{\"v\":1,\"id\":\"{}\",\"machine\":\"{}\",\"issuedAt\":{},\"epk\":\"{}\",\"newPinSealed\":{LONG}}}",
                "d".repeat(32),
                machine.to_hex(),
                t0 + 3,
                seal_to(&machine, "1234").0.to_hex()
            ),
        );
        mock.inject(wrap(&mistyped, &machine, 70, t0));
        w.wire_test_relay(mock.clone()).unwrap();
        let lock = Mutex::new(Some(w));
        lock.lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .set_screen_lock_state(true, true, true);

        let mut reasons = vec![poll_once_locked(&lock, t0 + 4).reason];
        {
            let mut guard = lock.lock().unwrap();
            let w = guard.as_mut().unwrap();
            let pending = format!("{:?}", w.screen_lock_pending);
            assert!(pending.contains(B), "{pending}");
            for pin in ["123456", LONG] {
                assert!(!pending.contains(pin), "{pending}");
            }
            let taken = w.take_screen_lock_reset();
            assert!(
                contains(taken.as_bytes(), LONG),
                "the take body alone carries it"
            );
            assert_eq!(w.report_screen_lock_reset(B, "applied", t0 + 5), Ok(true));
            let status = w.build_status(t0 + 5).unwrap().to_json();
            for pin in ["123456", LONG] {
                assert!(!status.contains(pin), "{status}");
            }
            for tags in w.break_glass.pending_audits() {
                let flat = tags.concat().join(" ");
                assert!(!flat.contains("123456") && !flat.contains(LONG), "{flat}");
            }
        }
        reasons.push(poll_once_locked(&lock, t0 + 6).reason);
        for r in &reasons {
            assert!(!r.contains("123456") && !r.contains(LONG), "{r}");
        }
        let mut files = Vec::new();
        files_under(&base, &mut files);
        assert!(files.iter().any(|p| p.ends_with("screen-lock/ledger.json")));
        for f in files {
            let bytes = std::fs::read(&f).unwrap_or_default();
            assert!(!contains(&bytes, LONG), "{} holds the PIN", f.display());
        }
        let ledger = std::fs::read_to_string(base.join("screen-lock/ledger.json")).unwrap();
        assert!(!ledger.contains("123456"), "{ledger}");
        let _ = std::fs::remove_dir_all(&base);
    }
}

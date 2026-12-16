//! Real daemon runtime assembly (the `real` feature). Wires the broker spine to
//! the live OS via the `charter-sys`/`charter-transport` `real` impls: the OS
//! CSPRNG entropy, the gift-wrap transport over the rustls websocket relay, the
//! three enactors over their real ports, and the subscribe -> verify -> enact ->
//! enforce loop. Compiles on the headless gate (so the integration is proven to
//! type-check end to end) and runs on a provisioned, paired host.
//!
//! Pure helpers (entropy fill, pairing load) are unit-tested here; the live
//! loop — which needs a bus, a relay, a guardian, and privilege — is VM-verified.

#![cfg(feature = "real")]

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use charter_primitives::{NostrEvent, PubKey};
use charter_proto::ClauseKind;
use charter_schedule::{
    day_key, enforcement_tz_of, is_valid_freeze_target, reconcile_freeze, EnforcerEffect,
    FreezeAction, WarnLevel,
};
use charter_spine::PollHealth;
use charter_sys::effects::{
    CgroupFreezer, RealApprovedExecStore, RealFlatpakOps, RealTrustDb, VtControl,
};
use charter_sys::persistence::{ChildClauseStore, PairingStore};
use charter_sys::relay::{PublishOutcome, RealRelayTransport, RelayIoError, RelayUrl};
use charter_sys::signer::RealMachineSigner;
use charter_sys::{Clock, RealSystem, SystemLayer};
use charter_transport::pairing::Pairing;
use charter_transport::{
    CharterTransport, Entropy, FetchedCuratorList, ReceivedClause, ReceivedGrant, TransportError,
};

use crate::atomic_file::atomic_write;
use crate::broker::Broker;
use crate::child_policy::resolve_child_policies;
use crate::dbus_service::{
    remaining_to_view, serve, signal_pump, ChannelEventSink, TimeLeftSnapshots,
};
use crate::device_limits::{home_for_uid, load_child_configs, uid_for_user, user_for_uid};
use crate::enactor::EnactorRegistry;
use crate::enactors::{AppOpenEnactor, ExecAllowEnactor, InstallFlatpakEnactor, TimeExtendEnactor};
use crate::enforce_mode::{observe_lines, EnforceMode};
use crate::enforcer_runtime::{lock_message, managed_freeze_target, EnforcerRuntime};
use crate::managed_guard::ManagedRoster;
use crate::multi_child::{ChildDecision, ExtensionInbox, MultiChildEnforcer};
use crate::ports::EventSink;
use crate::transport_facade::{classify_inbound, LocalInbound, PolledInbox, TransportFacade};
use crate::web_content::WebContentEnforcer;

/// STATUS-feed heartbeat: re-publish an unchanged child's state at least this
/// often (seconds), so the PWA stays fresh even without a state change.
const STATUS_HEARTBEAT_SECS: u64 = 60;

/// How long the app-inventory fingerprint+scan gets before the enforcement
/// tick stops waiting for it.
///
/// C1/N6, the part `spawn_blocking` alone does NOT fix: moving the scan off
/// the async executor stops it occupying an executor worker, but the tick
/// still `.await`ed the handle, so a `stat`/`read_dir` that never returns —
/// a ward mounting a hung FUSE filesystem at `~/.local/share/applications`
/// takes no privilege at all — stalled the enforcement loop just the same. No
/// lock, no sweep, no STATUS, indefinitely, which is the very DoS this was
/// asked to close. A real scan of a real desktop is milliseconds; five
/// seconds is generous.
const INVENTORY_BUDGET: Duration = Duration::from_secs(5);

/// After a timed-out scan, how long before trying again. A timed-out
/// `spawn_blocking` task cannot be cancelled — dropping its handle detaches
/// it, and the thread stays parked on the hung path forever — so retrying
/// every 2s tick would burn a blocking-pool thread each time and exhaust the
/// pool within the hour. This also rate-limits the log line to one per
/// window.
const INVENTORY_RETRY_AFTER_STALL_SECS: i64 = 300;

/// Await an inventory task under a hard budget. `None` = "no answer this
/// tick" — a timeout, or a task that panicked — and the caller MUST carry on
/// with whatever inventory it already had. A stale app list is a cosmetic
/// loss the guardian may not even notice; a wedged enforcement loop is a
/// child with no limits.
async fn inventory_within<F, T>(budget: Duration, task: F) -> Option<T>
where
    F: std::future::Future<Output = Result<T, tokio::task::JoinError>>,
{
    match tokio::time::timeout(budget, task).await {
        Ok(Ok(value)) => Some(value),
        // A panicked scan task is the same answer as a hung one: keep what we
        // had. It must never become an `.expect()` that takes the daemon down
        // over a ward-writable directory.
        Ok(Err(_)) | Err(_) => None,
    }
}

/// Did the inventory scan ANSWER? (D3 — named, not inlined, so the
/// unknown-vs-empty distinction below is a testable decision rather than a
/// `.is_some()` a refactor can quietly flip to `true`.)
///
/// `None` from [`inventory_within`] means the scan timed out or panicked — it
/// does NOT mean "this device has no apps". Everything downstream turns on
/// that difference; see [`user_installed_for_classify`].
fn inventory_answered<T>(seed: &Option<T>) -> bool {
    seed.is_some()
}

/// The `user_installed` argument [`crate::focus::classify`] gets this tick.
///
/// **`None` (inventory UNKNOWN) is not `Some(empty)` (inventory KNOWN to hold
/// nothing).** §2.4's gate refuses free learning time to a `flatpak install
/// --user` impostor of a governed app id, and it can only do that if it knows
/// what the ward installed. An empty set is a positive claim — *"nothing here
/// is user-installed"* — so handing one over while the scan has never
/// answered switches the gate off silently.
///
/// That is reachable with no privilege: a ward mounts a hung FUSE filesystem
/// at `~/.local/share/applications`, reboots so the SEED scan is the one that
/// wedges, then `flatpak install --user`s a governed learning app. Every
/// retry times out and backs off 300 s, so the free time persists. While the
/// inventory is unknown this returns `None` and `classify` fails that arm
/// CLOSED to `Bucket::Screen` — learning's documented fail direction.
fn user_installed_for_classify(
    known: bool,
    inventory: &[charter_proto::status::AppRef],
) -> Option<std::collections::BTreeSet<String>> {
    known.then(|| crate::focus::user_installed_ids(inventory))
}

/// The fully-concrete broker the real daemon runs.
pub type RealBroker = Broker<RealSystem, RealTransportFacade, RealEntropy>;

/// Default on-disk locations + managed identity. Overridable for the VM.
pub struct DaemonConfig {
    /// Machine identity key (hex, 0600). Created on first boot if absent.
    pub key_path: String,
    /// The managed child's uid — derives the freeze target (`app.slice`).
    pub managed_uid: u32,
    /// Seconds between poll + enforcement ticks.
    pub poll_interval_secs: u64,
    /// Per-child device-only limits dir (`<user>.json` each) — multi-child, no
    /// guardian app needed.
    pub child_limits_dir: String,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            key_path: "/var/lib/charter/machine.key".into(),
            managed_uid: 1000,
            poll_interval_secs: 10,
            child_limits_dir: "/etc/charter/limits.d".into(),
        }
    }
}

/// OS CSPRNG entropy for ephemeral keys + nonces (`/dev/urandom`). Opened per
/// fill — a few draws per publish, never on a hot path.
pub struct RealEntropy;

impl Entropy for RealEntropy {
    fn fill(&self, buf: &mut [u8]) {
        use std::io::Read as _;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                return;
            }
        }
        // `/dev/urandom` is effectively never unavailable on Linux; if it is, the
        // daemon must not proceed with a predictable nonce.
        panic!("charterd: /dev/urandom unavailable — cannot generate entropy");
    }
}

/// Bridges the broker's [`TransportFacade`] onto the real gift-wrap transport
/// (`CharterTransport`) over the rustls websocket relay. Poll failures surface
/// as empty batches (offline is "nothing delivered", never a crash) — but the
/// underlying `RelayIoError::Unreachable` / per-relay `PublishOutcome::Failed`
/// are not thrown away: they accumulate in `relay_unreachable`/`publish_failed`
/// for `poll_health()` to read (and reset) once per broker `poll_once` round.
pub struct RealTransportFacade {
    inner: CharterTransport<RealRelayTransport, RealEntropy>,
    guardian: PubKey,
    machine: PubKey,
    relay_unreachable: std::sync::atomic::AtomicBool,
    publish_failed: std::sync::atomic::AtomicU32,
}

/// Scan-to-pair: while an unpaired ward has a live pairing token on screen,
/// watch the relay for a guardian's offer and pin the one that proves it.
///
/// This is the ONLY thing an unpaired ward listens for. It costs nothing when
/// no QR is showing — `pair_token::current` returns `None` and the tick is a
/// no-op — so a device-only ward that never pairs simply idles here forever.
///
/// On success the daemon restarts, coming back up through the paired arm with
/// a broker, enforcement, and the guardian's clauses.
fn spawn_pair_listener(machine_sk: [u8; 32], limits_dir: String) {
    tokio::spawn(async move {
        let paths = crate::pair_commit::PinPaths {
            limits_dir,
            ..crate::pair_commit::PinPaths::production()
        };
        let machine = PubKey::from_bytes(
            charter_crypto::xonly_pubkey(&machine_sk).expect("valid machine secret"),
        );
        let transport =
            RealTransportFacade::new(machine_sk, machine, crate::pair_listener::pair_relays());
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(
                crate::pair_listener::POLL_INTERVAL_SECS,
            ))
            .await;
            let now = charter_sys::clock::Clock::now_utc(&charter_sys::clock::RealClock::default());
            // Cheap guard first: no QR on screen means nothing to accept, so
            // we never even hit the relay.
            if crate::pair_token::current(&paths.token, now).is_none() {
                continue;
            }
            let since = now.saturating_sub(crate::pair_token::TOKEN_TTL_SECS);
            let offers = transport.poll_pair_offers(since, now).await;
            if offers.is_empty() {
                continue;
            }
            let Some(subject) = crate::pair_listener::draw_subject() else {
                continue;
            };
            if crate::pair_listener::try_pair_once(&paths, machine, &offers, subject, now).is_some()
            {
                let _ = std::process::Command::new("systemctl")
                    .args(["try-restart", "charterd.service"])
                    .status();
                return;
            }
        }
    });
}

impl RealTransportFacade {
    /// Build from the machine secret + pinned guardian + relay set.
    ///
    /// Panics on an unusable machine secret — kept for callers that have
    /// always treated that as unrecoverable (the pair listener, which has no
    /// pairing yet to fall back on). `run`'s own construction sites use
    /// [`Self::try_new`] instead, so a corrupted secret on an already-paired
    /// device degrades to cached-clause enforcement rather than aborting
    /// (B4).
    pub fn new(machine_sk: [u8; 32], guardian: PubKey, relays: Vec<RelayUrl>) -> Self {
        Self::try_new(machine_sk, guardian, relays).expect("valid machine secret")
    }

    /// Fallible counterpart to [`Self::new`] — `Err(TransportError)` instead
    /// of a panic when the machine secret does not derive a valid key (B4).
    pub fn try_new(
        machine_sk: [u8; 32],
        guardian: PubKey,
        relays: Vec<RelayUrl>,
    ) -> Result<Self, TransportError> {
        let inner = CharterTransport::try_new(
            RealRelayTransport::default()
                .with_auth_signer(Arc::new(RealMachineSigner::from_secret(machine_sk))),
            RealEntropy,
            machine_sk,
            guardian,
            relays,
        )?;
        let machine = inner.machine_pubkey();
        Ok(Self {
            inner,
            guardian,
            machine,
            relay_unreachable: std::sync::atomic::AtomicBool::new(false),
            publish_failed: std::sync::atomic::AtomicU32::new(0),
        })
    }

    /// Attach the local link's outbox (a [`crate::local_link::LateSink`]):
    /// every machine→guardian wrap this facade builds — REQUEST, AUDIT,
    /// STATUS — is offered to it before relay IO starts, the identical wrap
    /// the relays receive. Offering never blocks on the network.
    pub fn with_local_sink(mut self, sink: Arc<dyn charter_link::LocalSink>) -> Self {
        self.inner.set_local_sink(sink);
        self
    }

    /// Record a poll's per-relay `Result`, folding `Unreachable` into the
    /// health accumulator instead of throwing it away — the shape every
    /// `poll_*` wrapper below shares.
    ///
    /// 04-G5 (M1): every relay operation ends here or in [`Self::record_publish`]'s
    /// callers, so this is also where the watchdog is fed BETWEEN operations —
    /// `Broker::poll_once` runs five queries plus a publish per audit, each up
    /// to 16 s per relay, and pinging only around the whole poll let a slow
    /// relay set run the 180 s window out.
    fn record_poll<T>(&self, r: Result<Vec<T>, RelayIoError>) -> Vec<T> {
        crate::watchdog::ping_from_enforcement_task();
        match r {
            Ok(v) => v,
            Err(RelayIoError::Unreachable(_)) => {
                self.relay_unreachable
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Vec::new()
            }
        }
    }

    /// Record a publish's per-relay outcomes, folding any `Failed` entries
    /// into the health accumulator.
    fn record_publish(&self, outcomes: Vec<(RelayUrl, PublishOutcome)>) {
        let failed = outcomes
            .iter()
            .filter(|(_, o)| matches!(o, PublishOutcome::Failed(_)))
            .count() as u32;
        if failed > 0 {
            self.publish_failed
                .fetch_add(failed, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Publish a gift-wrapped STATUS (kind 31114) to the pinned guardian.
    /// Best-effort — a failed publish is a dropped update, never a crash.
    /// Returns whether at least one relay accepted it (L2: the one-shot
    /// enforcement-gap figure is retired only once it has actually left).
    pub async fn emit_status(&self, status_json: &str, now: u64) -> bool {
        let outcomes = self.inner.emit_status(status_json, now).await;
        crate::watchdog::ping_from_enforcement_task();
        let delivered = outcomes
            .iter()
            .any(|(_, o)| matches!(o, PublishOutcome::Ok));
        self.record_publish(outcomes);
        delivered
    }

    /// Poll PAIR_OFFERs addressed to this machine (the unpaired scan-to-pair
    /// door). Best-effort: a relay outage is "no offers this tick", never a
    /// crash on a ward that is still enforcing limits offline.
    pub async fn poll_pair_offers(
        &self,
        since: u64,
        now: u64,
    ) -> Vec<charter_transport::transport::ReceivedPairOffer> {
        self.record_poll(self.inner.poll_pair_offers(since, now).await)
    }
}

#[async_trait]
impl TransportFacade for RealTransportFacade {
    async fn publish_request(&self, request_json: &str, now: u64) {
        let outcomes = self.inner.submit_request(request_json, now).await;
        crate::watchdog::ping_from_enforcement_task();
        self.record_publish(outcomes);
    }
    async fn poll_grants(&self, since: u64, now: u64) -> Vec<ReceivedGrant> {
        self.record_poll(self.inner.poll_grants(since, now).await)
    }
    async fn poll_clauses(&self, since: u64, now: u64) -> Vec<ReceivedClause> {
        self.record_poll(self.inner.poll_clauses(since, now).await)
    }
    async fn poll_usage_syncs(&self, since: u64, now: u64) -> Vec<(NostrEvent, PubKey)> {
        self.record_poll(self.inner.poll_usage_syncs(since, now).await)
    }
    /// The guardian's "Disconnect this device" (S7). Best-effort like every
    /// other poll: a relay outage is "no releases this tick", never a crash on
    /// a ward that is still enforcing limits offline.
    async fn poll_releases(&self, since: u64, now: u64) -> Vec<(NostrEvent, PubKey)> {
        self.record_poll(self.inner.poll_releases(since, now).await)
    }
    async fn poll_curator_lists(&self, curators: &[PubKey], since: u64) -> Vec<FetchedCuratorList> {
        self.record_poll(self.inner.poll_curator_lists(curators, since).await)
    }
    async fn emit_audit(&self, tags: Vec<Vec<String>>, now: u64) {
        let outcomes = self.inner.emit_audit(tags, now).await;
        crate::watchdog::ping_from_enforcement_task();
        self.record_publish(outcomes);
    }
    fn pinned_guardian(&self) -> PubKey {
        self.guardian
    }
    fn machine_pubkey(&self) -> PubKey {
        self.machine
    }
    /// A guardian wrap that arrived over the local link: the same NIP-59
    /// unwrap as every `poll_*` above (`CharterTransport::unwrap_inbound`),
    /// sorted by inner kind the same way. CPU only, no IO.
    fn unwrap_local(&self, wrap: &NostrEvent, now: u64) -> Option<LocalInbound> {
        self.inner
            .unwrap_inbound(wrap, now)
            .map(|(event, seal_author)| classify_inbound(event, seal_author))
    }
    /// The whole inbox in ONE relay read, opened once and sorted by kind
    /// (the per-kind polls above each read the window again, and cannot
    /// resume a window a relay left unfinished). An unreachable relay set
    /// is an empty, unfinished read, so the broker keeps its `since`.
    async fn poll_inbox(&self, since: u64, now: u64) -> Option<PolledInbox> {
        let read = self.inner.poll_inbox(since, now).await;
        crate::watchdog::ping_from_enforcement_task();
        Some(match read {
            Ok(read) => PolledInbox {
                flooded_seconds: u32::try_from(read.flooded.len()).unwrap_or(u32::MAX),
                ..PolledInbox::sort(read.events, read.complete)
            },
            Err(RelayIoError::Unreachable(_)) => {
                self.relay_unreachable
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                PolledInbox::default()
            }
        })
    }
    fn poll_health(&self) -> PollHealth {
        PollHealth {
            relays_unreachable: self
                .relay_unreachable
                .swap(false, std::sync::atomic::Ordering::Relaxed),
            publish_failed: self
                .publish_failed
                .swap(0, std::sync::atomic::Ordering::Relaxed),
        }
    }
    fn owed_floor(&self) -> Option<u64> {
        self.inner.owed_floor()
    }
}

/// Load the pinned pairing (guardian pubkey + relays) from the persisted store.
fn load_pairing<S: SystemLayer>(sys: &S) -> Option<Pairing> {
    let json = sys.pairing().load().ok().flatten()?;
    let mut pairing = serde_json::from_str::<Pairing>(&json).ok()?;
    if charter_transport::relay_config::migrate_legacy_relays(&mut pairing) {
        let json = serde_json::to_string_pretty(&pairing).ok()?;
        if let Err(e) = sys.pairing().save(&json) {
            eprintln!("charterd: could not persist relay recovery: {e:?}");
        }
    }
    Some(pairing)
}

/// Build the broker over the real ports. The shared `enforcer` handle is also
/// used by the enforcement loop, so `time.extend` enact + the tick agree on one
/// ledger.
fn build_broker(
    sys: RealSystem,
    transport: RealTransportFacade,
    enforcer: Arc<Mutex<EnforcerRuntime>>,
    events: Box<dyn EventSink>,
    subject: PubKey,
    extension_inbox: ExtensionInbox,
) -> RealBroker {
    let mut registry = EnactorRegistry::new();
    registry.register(Box::new(InstallFlatpakEnactor::new(RealFlatpakOps)));
    registry.register(Box::new(ExecAllowEnactor::new(
        RealApprovedExecStore::default(),
        RealTrustDb,
    )));
    // The inbox routes each applied extension to the live MultiChildEnforcer the
    // enforce loop drives (the `enforcer` handle only feeds the D-Bus readout).
    registry.register(Box::new(
        TimeExtendEnactor::new(enforcer).with_inbox(extension_inbox),
    ));
    // app.open enacts nothing (the apps clause carries the hold) — registered
    // purely so an allowed ask reaches `Enacted` instead of stalling as
    // `Failed` with no enactor at all (see `AppOpenEnactor`'s module doc).
    registry.register(Box::new(AppOpenEnactor));
    Broker::new(sys, transport, RealEntropy, registry, events, subject)
}

/// The uid of the active (foreground) session on the seat (`CHARTER_SEAT`
/// overrides `seat0`). The only user whose time is charged. Degrades to `None`
/// if logind is unresponsive — see `loginctl_value` for why that must never
/// block.
///
/// This is now ALL logind is asked for on the metering path. The session id it
/// used to return alongside the uid existed to feed `session_activity`, which
/// read logind's `IdleHint`/`LockedHint` — and those are ward-settable (see
/// [`crate::focus::activity_from_dpms`]). Activity comes from the X server's
/// DPMS power state instead, so there is nothing left to resolve a sid for.
fn active_session_uid() -> Option<u32> {
    let seat = std::env::var("CHARTER_SEAT").unwrap_or_else(|_| "seat0".into());
    let sid = loginctl_value(&["show-seat", &seat, "--property=ActiveSession"])?;
    loginctl_value(&["show-session", &sid, "--property=User"])?
        .parse()
        .ok()
}

/// The active (foreground) session's `DISPLAY` + `XAUTHORITY`, read from its
/// leader process's environment. charterd runs as root, so it can read any
/// `/proc/<pid>/environ`. Display managers (LightDM/GDM) put the Xauthority in
/// varying runtime paths and each session gets its own `:N` display, so reading
/// the live session env is the only reliable, DM-agnostic source — hardcoding
/// `:0` + `~/.Xauthority` breaks multi-session (switch-user) and multi-child.
/// Returns `(display, xauthority?)`; `None` if the session/leader/env is
/// unavailable (the caller falls back).
fn active_session_x() -> Option<(String, Option<String>)> {
    // Authoritative path: the foreground VT names the display — the Xorg
    // process serving that VT names its own display + auth cookie in its argv
    // (e.g. `Xorg :1 -auth /var/run/lightdm/root/:1 vt8`). Under a user switch
    // there are MULTIPLE X servers (:0 on vt7, :1 on vt8, ...) — resolving by
    // VT targets the one the child is actually looking at; anything else
    // draws the lock into another session's void. The VT comes from (verified
    // on Mint/lightdm — switched sessions have EMPTY logind TTY and Display
    // properties, and the `lightdm --session-child` leader carries no DISPLAY
    // in its environ, so those are useless here):
    //   1. the kernel's own console state, /sys/class/tty/tty0/active — no
    //      logind involved, so it works even when logind is wedged (a frozen
    //      session's half-dead FIFOs can spin logind's event loop; observed
    //      live on Mint 22);
    //   2. the active session's VTNr via loginctl (populated even when TTY is
    //      empty) — the fallback for exotic seats where tty0 is absent.
    let kernel_vt = std::fs::read_to_string("/sys/class/tty/tty0/active")
        .ok()
        .map(|s| s.trim().to_string());
    let session_vt = || {
        let seat = std::env::var("CHARTER_SEAT").unwrap_or_else(|_| "seat0".into());
        loginctl_value(&["show-seat", &seat, "--property=ActiveSession"])
            .and_then(|sid| loginctl_value(&["show-session", &sid, "--property=VTNr"]))
            .map(|n| format!("tty{n}"))
    };
    let found = kernel_vt
        .and_then(|tty| xorg_for_vt(&tty))
        .or_else(|| session_vt().and_then(|tty| xorg_for_vt(&tty)));
    // L3: this runs every tick for every governed child, so a box sitting on a
    // text VT or a Wayland session would log a line (and pay the loginctl
    // calls below) every couple of seconds. Log the TRANSITION, not the state
    // — the same discipline as the Named model's `display_unreadable` line.
    static DISPLAY_MISSING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let was_missing = DISPLAY_MISSING.swap(found.is_none(), std::sync::atomic::Ordering::Relaxed);
    if found.is_some() && was_missing {
        eprintln!("charterd: the active display resolves again");
    }
    if found.is_none() && !was_missing {
        // Say WHICH kind of failure this is. A Wayland session has no Xorg to
        // find, so the search above can only ever fail — and the cgroup freeze
        // still lands, leaving the ward staring at a dead desktop with no panel,
        // no reason and no way to ask for more time. That is the one outcome
        // this daemon must never produce silently, and until a Wayland lock
        // exists the least we owe the family is a log line naming it rather
        // than a generic miss that reads like a transient hiccup.
        let session_type =
            loginctl_value(&["show-session", "--property=Type", "self"]).or_else(|| {
                let seat = std::env::var("CHARTER_SEAT").unwrap_or_else(|_| "seat0".into());
                loginctl_value(&["show-seat", &seat, "--property=ActiveSession"])
                    .and_then(|sid| loginctl_value(&["show-session", &sid, "--property=Type"]))
            });
        match display_protocol_note(session_type.as_deref()) {
            Some(note) => eprintln!("charterd: {note}"),
            None => eprintln!("charterd: active display resolution failed (no trusted Xorg on the active VT) — falling back to CHARTER_DISPLAY; logged once until it resolves"),
        }
    }
    found
}

/// The log line for a session whose display protocol the on-screen lock cannot
/// draw on. `None` means "nothing special about this session" — the caller then
/// reports the ordinary miss.
///
/// Pure so it is unit-tested; the loginctl call that feeds it is not.
fn display_protocol_note(session_type: Option<&str>) -> Option<&'static str> {
    match session_type
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("wayland") => Some(
            "the active session is WAYLAND — charter-lock is an X11 client, so no lock \
             panel can be shown. Apps are still frozen when time is up, but the ward sees \
             no explanation and cannot ask for more time. Use an X11 (Xorg) session until \
             a Wayland lock ships.",
        ),
        _ => None,
    }
}

/// One `--value` property from loginctl, `None` if empty/unavailable.
///
/// Hard 2s timeout: loginctl talks to logind, and a wedged logind (see
/// `active_session_x`) would otherwise hang `.output()` forever — taking the
/// whole enforcement tick loop down with it. The enforcer must degrade
/// (skip a tick's accounting), never stall.
fn loginctl_value(args: &[&str]) -> Option<String> {
    let out = Command::new("timeout")
        .arg("2")
        .arg("loginctl")
        .args(args)
        .arg("--value")
        .output()
        .ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// The display + auth cookie of the Xorg process serving `tty` (e.g. "tty8"),
/// read from its argv (`vt8` names the VT, `:1` the display, `-auth` the
/// cookie).
fn xorg_for_vt(tty: &str) -> Option<(String, Option<String>)> {
    let vt_arg = format!("vt{}", tty.strip_prefix("tty")?);
    for args in xorg_processes() {
        if args.contains(&vt_arg) {
            if let Some(display) = display_from_xorg_args(&args) {
                return Some((display, parse_xorg_auth_arg(&args)));
            }
        }
    }
    None
}

/// The bare `:N` display arg in an Xorg argv.
fn display_from_xorg_args(args: &[String]) -> Option<String> {
    args.iter()
        .find(|a| a.len() > 1 && a.starts_with(':') && a[1..].chars().all(|c| c.is_ascii_digit()))
        .cloned()
}

/// Argv of every running Xorg process that charterd TRUSTS to be the display
/// manager's X server (see [`is_trusted_xorg`]).
///
/// H1: argv is ward-controlled (`exec -a Xorg ...`), and since the DPMS idle
/// rule this snapshot decides whether a tick is charged at all — a ward-run
/// fake server answering "powered down, no input" would never be charged. So
/// argv only NAMES the display and cookie of a process whose identity has
/// already been established from what the ward cannot forge: its real uid and
/// the owner and name of the executable the kernel actually mapped. A session
/// with no trusted Xorg gets no snapshot, and no snapshot is charged (the
/// Session baseline) — never treated as idle.
fn xorg_processes() -> Vec<Vec<String>> {
    use std::os::unix::fs::MetadataExt as _;
    let mut found = Vec::new();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return found,
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let real_uid = std::fs::read_to_string(dir.join("status"))
            .ok()
            .and_then(|s| real_uid_from_status(&s));
        let exe_path = std::fs::read_link(dir.join("exe")).ok();
        // `metadata` follows the magic link to the mapped inode itself, not a
        // path lookup the ward could race (see `ancestry::exe_owner_uid`).
        let exe_owner = std::fs::metadata(dir.join("exe")).ok().map(|m| m.uid());
        if !is_trusted_xorg(real_uid, exe_path.as_deref(), exe_owner) {
            continue;
        }
        let cmdline = match std::fs::read(dir.join("cmdline")) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let args: Vec<String> = cmdline
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let is_xorg = args
            .first()
            .map(|a| a.ends_with("Xorg") || a.ends_with("/X"))
            .unwrap_or(false);
        if is_xorg {
            found.push(args);
        }
    }
    found
}

/// The real uid (the first field of the `Uid:` line) from the text of a
/// `/proc/<pid>/status` file.
fn real_uid_from_status(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
}

/// Whether a process is an X server charterd may take its display from: its
/// REAL uid is root (the display manager starts Xorg as root; a ward cannot
/// give their own process real uid 0), AND the executable the kernel mapped is
/// a root-owned file named exactly `Xorg` (`/usr/lib/xorg/Xorg`,
/// `/usr/bin/Xorg`). A root-owned `Xvfb`/`Xvnc` is not enough — the ward can
/// start either themselves — and an unknown on any input is untrusted.
///
/// A running server whose package was upgraded underneath it reads back as
/// `.../Xorg (deleted)`; the inode is still the root-owned one that was
/// mapped, so it stays trusted until the next restart.
///
/// Pure so it is unit-tested; the `/proc` reads that feed it are not.
fn is_trusted_xorg(
    real_uid: Option<u32>,
    exe_path: Option<&std::path::Path>,
    exe_owner: Option<u32>,
) -> bool {
    if real_uid != Some(0) || exe_owner != Some(0) {
        return false;
    }
    let Some(name) = exe_path
        .and_then(|p| p.to_str())
        .map(|p| p.strip_suffix(" (deleted)").unwrap_or(p))
        .and_then(|p| std::path::Path::new(p).file_name())
    else {
        return false;
    };
    name == "Xorg"
}

/// The X authority file a display's X server was started with, read from the
/// Xorg process's own `-auth <path>` argument (e.g. the LightDM root cookie
/// `/var/run/lightdm/root/:1`). This is the authoritative, DM-agnostic cookie a
/// root process needs to draw on that display — the session leader's
/// `XAUTHORITY` env / `~/.Xauthority` are frequently absent or wrong on
/// LightDM/Mint, which is what made the lock fail with "Authorization required".
fn xorg_auth_for_display(display: &str) -> Option<String> {
    xorg_processes()
        .iter()
        // The Xorg process serving exactly this display (a bare `:N` arg).
        .find(|args| args.iter().any(|a| a == display))
        .and_then(|args| parse_xorg_auth_arg(args))
}

/// Extract the value following `-auth` in an Xorg argv.
fn parse_xorg_auth_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-auth" {
            return it.next().cloned();
        }
    }
    None
}

/// Argv to pop a desktop notification in the CHILD's session (as the child, so
/// their session bus accepts it). charterd is root, so `runuser` drops to the
/// child and `env` supplies their display + session bus. `notify-send` ships
/// with libnotify (present on Cinnamon).
fn notify_argv(user: &str, uid: u32, display: &str, summary: &str, body: &str) -> Vec<String> {
    vec![
        "runuser".to_string(),
        "-u".to_string(),
        user.to_string(),
        "--".to_string(),
        "env".to_string(),
        format!("DISPLAY={display}"),
        format!("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus"),
        "notify-send".to_string(),
        "-u".to_string(),
        "critical".to_string(),
        "-a".to_string(),
        "Kintrinsic".to_string(),
        summary.to_string(),
        body.to_string(),
    ]
}

/// Fire-and-forget a warning notification to the child (best-effort; a missing
/// notify-send or session is never fatal to enforcement).
fn notify_child(passwd: &str, uid: u32, display: &str, summary: &str, body: &str) {
    if let Some(user) = user_for_uid(passwd, uid) {
        let argv = notify_argv(&user, uid, display, summary, body);
        if let Ok(mut child) = Command::new(&argv[0]).args(&argv[1..]).spawn() {
            // Reap in a detached thread so a fire-and-forget notification never
            // leaves a zombie in this long-running root daemon's process table.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn child_usage_path(uid: u32) -> String {
    format!("/var/lib/charter/children/{uid}.usage.json")
}
/// The extension ledger sits beside the usage one, under the same mode, and
/// is written the same way. Two files rather than one so that neither can be
/// lost or torn by a write of the other, and so an operator reading
/// `/var/lib/charter/children/` can see at a glance what the ward has SPENT
/// and what they have been GIVEN.
fn child_extension_path(uid: u32) -> String {
    format!("/var/lib/charter/children/{uid}.extension.json")
}

/// Both of one child's persisted ledgers, in the order
/// `MultiChildEnforcer::sync` wants them: `(usage, extension)`.
///
/// The extension half used to be missing entirely — `snapshots()` produced
/// it, the persist loop named it `_ext` and dropped it, and nothing ever read
/// one back. See `ChildEnforcer::restore_extension` for what that cost.
fn load_child_ledgers(uid: u32) -> (Option<String>, Option<String>) {
    (
        std::fs::read_to_string(child_usage_path(uid)).ok(),
        std::fs::read_to_string(child_extension_path(uid)).ok(),
    )
}
/// Write one child's day-ledger, **0600** (review 2026-08-07), atomically.
///
/// These land under the default umask, i.e. world-readable, so on a shared
/// family box every local account could read every other child's ledger — how
/// long they had been on the computer, minute by minute. The world-readable
/// STATE files (`/run/charter/state/<user>.json`) are a deliberate decision,
/// documented, because the tray has to read the calling user's own; the usage
/// ledgers were never part of that decision and nothing outside this root
/// daemon reads them.
///
/// The mode is carried by the write rather than trusted to a umask: an
/// existing file keeps its old permissions through a plain write, so a ledger
/// created before that change would stay 0644 forever otherwise.
///
/// This was a bare `std::fs::write` — `O_TRUNC` then write, with no fsync and
/// no rename. It runs every slow tick (10 s by default), and a ward who holds
/// the power button through that window leaves a truncated file behind;
/// `restore_usage` swallows a snapshot that will not parse, so the child came
/// back with the whole day's accrued time gone. Repeatable at will, in the
/// fail-open direction. Now temp + fsync + rename, via [`atomic_write`].
///
/// A failure is no longer just logged: the result goes to the
/// [`UsageSaveGuard`](crate::usage_save_guard::UsageSaveGuard), which holds
/// the child's budget paused once saves have failed for five minutes
/// (R3-H1) — at once if they fail for want of space, inodes or quota
/// (R4-1) — and names each transition for the log.
fn save_child_usage(
    guard: &mut crate::usage_save_guard::UsageSaveGuard,
    uid: u32,
    usage: &str,
    mono_secs: u64,
) {
    use crate::usage_save_guard::SaveTransition;
    let result = atomic_write(&child_usage_path(uid), usage.as_bytes(), 0o600);
    match guard.record(uid, &result, mono_secs) {
        Some(SaveTransition::StartedFailing(e)) => eprintln!(
            "charterd: could not persist the usage ledger for uid {uid} ({e}) — \
             the day's accrued time is still being enforced from memory; the \
             budget is held paused if this lasts {} minutes",
            crate::usage_save_guard::USAGE_UNSAVED_AFTER_SECS / 60
        ),
        Some(SaveTransition::Tripped) => eprintln!(
            "charterd: the usage ledger for uid {uid} has not saved for {} minutes — \
             holding their budget paused until a save lands (is the state \
             filesystem out of space or inodes?)",
            crate::usage_save_guard::USAGE_UNSAVED_AFTER_SECS / 60
        ),
        Some(SaveTransition::TrippedStorageFull(e)) => eprintln!(
            "charterd: could not persist the usage ledger for uid {uid} ({e}) — \
             the state filesystem is out of space, inodes or quota, which a ward \
             can cause at will; holding their budget paused until a save lands"
        ),
        Some(SaveTransition::Recovered { was_tripped: true }) => {
            eprintln!("charterd: the usage ledger for uid {uid} saves again — budget released")
        }
        Some(SaveTransition::Recovered { was_tripped: false }) => {
            eprintln!("charterd: the usage ledger for uid {uid} saves again")
        }
        None => {}
    }
}

/// Write one child's extension ledger — the guardian's given minutes and how
/// much of them is spent — with the same durability and mode as the usage
/// one. A failure here means a reboot loses today's grants, which is
/// fail-closed for the ward, so it is reported and never fatal.
fn save_child_extension(uid: u32, extension: &str) -> bool {
    match atomic_write(&child_extension_path(uid), extension.as_bytes(), 0o600) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "charterd: could not persist the extension ledger for uid {uid} ({e}) — \
                 a restart would lose any time given today"
            );
            false
        }
    }
}

/// Step 1c for one ward: apply every live gift filed for `subject` (see
/// `charter_spine::gifts::live_gifts`) to its extension ledger, returning
/// the ids applied, for retirement once that ledger is saved. The ledger's
/// id keeps a gift re-read on a later tick to one application.
fn apply_live_gifts<S: SystemLayer>(
    sys: &S,
    multi: &mut MultiChildEnforcer,
    uid: u32,
    subject: &str,
    now: i64,
    buckets: Option<&charter_schedule::GrantBuckets>,
    times: Option<&charter_spine::times::GrantTimes>,
) -> Vec<String> {
    let mut applied = Vec::new();
    for body in charter_spine::gifts::live_gifts(sys.child_clauses(), subject, now as u64) {
        let Some(minutes) = body.minutes_now(now as u64) else {
            continue;
        };
        // A named-times gift tops up that bucket's own pool; a plain gift
        // (no groupId — every gift before named-times, and any gift a
        // guardian still addresses to the whole device) lands exactly as
        // before. Named-times gifts never touch stand-down: a stand-down
        // is checked separately by the enforcer core and a bucket pool
        // has no bearing on it. A groupId naming a bucket that no longer
        // exists (deleted, or the buckets clause never arrived) must NOT
        // vanish silently — that is exactly "Mum gave me time and
        // nothing happened" — so it falls back to the whole-device pool,
        // generously, exactly like a groupId-less gift.
        let reqid = format!("gift:{}", body.id);
        let lock_reason = multi.remaining(uid, now).and_then(|r| r.reason);
        match gift_route(&body, lock_reason, buckets) {
            GiftRoute::Bucket(group_id) => {
                multi.apply_bucket_extension(uid, now, &reqid, minutes, &group_id);
            }
            // §Times: minutes of a NAMED time land in that time's own pool
            // and run as that time. An id the device's `times` clause does
            // not define enacts no extra time (banked for a clause that
            // lands later today, never run as Free) — logged once, on the
            // application, not on every re-read of the clause.
            GiftRoute::Time(time_id) => {
                let newly = multi.apply_time_extension(uid, now, &reqid, minutes, &time_id);
                if newly && !crate::times_routing::is_known(times, &time_id) {
                    eprintln!(
                        "charterd: gift {} for uid {uid} names time {time_id:?}, which this \
                         device's times clause does not define — no extra time until it does",
                        body.id
                    );
                }
            }
            GiftRoute::Dimension(dim) => {
                if body.group_id.is_some() {
                    eprintln!(
                        "charterd: gift {} named unknown group {:?} for uid {uid} — \
                         routing to the whole-device pool instead",
                        body.id, body.group_id
                    );
                }
                multi.apply_extension(uid, now, &reqid, minutes, dim);
            }
        }
        applied.push(body.id.clone());
    }
    applied
}

/// Stamp a ward's STATUS with today's minute journals, each omitted while
/// empty rather than sent as an all-zero bitmap: every active minute (the
/// union-rule input) and the chargeable ones (learning excluded, which the
/// guardian pools into USAGE_SYNC). Also the count of clauses the pairing
/// floor refused, absent while none.
fn stamp_status_journals(
    status: &mut charter_proto::StatusPayload,
    multi: &MultiChildEnforcer,
    uid: u32,
    now: i64,
    floor_refusals: u32,
) {
    status.active_minutes_today = multi.minutes_today_b64(uid, now);
    status.chargeable_minutes_today = multi.chargeable_minutes_today_b64(uid, now);
    status.pairing_floor_refusals = (floor_refusals > 0).then_some(floor_refusals);
}

/// The gifts this tick's saves let go: a `(subject, id)` only once every
/// ward that applied it this tick (two accounts can share a guardian's
/// subject) has had its extension ledger saved.
fn gifts_to_retire(
    applied: &std::collections::BTreeMap<u32, Vec<(String, String)>>,
    saved: &std::collections::BTreeSet<u32>,
) -> Vec<(String, String)> {
    let mut out: std::collections::BTreeSet<(String, String)> = applied
        .iter()
        .filter(|(uid, _)| saved.contains(uid))
        .flat_map(|(_, gifts)| gifts.iter().cloned())
        .collect();
    for (uid, gifts) in applied {
        if !saved.contains(uid) {
            for g in gifts {
                out.remove(g);
            }
        }
    }
    out.into_iter().collect()
}

/// Retire gifts whose wards' extension ledgers have all been saved (see
/// [`gifts_to_retire`]): from now on those ledgers hold them, so the pending
/// gift record need not. A gift whose retirement fails stays live and is
/// applied again (the ledger's id makes that a no-op) and retired on a
/// later save.
fn retire_applied_gifts<S: SystemLayer>(sys: &S, applied: Vec<(String, String)>, now: u64) {
    for (subject, id) in applied {
        if let Err(e) = charter_spine::gifts::retire_gift(sys.child_clauses(), &subject, &id, now) {
            eprintln!("charterd: could not retire applied gift {id} ({e}); it is retried");
        }
    }
}

/// The recovery pause flag. Lives under the unit's `RuntimeDirectory=charter`
/// (`/run/charter`, root-owned) so a managed child can't write it and a forgotten
/// pause **self-heals on reboot** — it can never durably disable a child's
/// limits. `CHARTER_PAUSE_FLAG` overrides for tests/VM.
fn pause_flag_path() -> String {
    std::env::var("CHARTER_PAUSE_FLAG").unwrap_or_else(|_| "/run/charter/paused".into())
}

/// How long a recovery pause may last before it lapses on its own (03-G5).
///
/// A pause is a recovery tool: "let me at this machine for a bit". It had no
/// expiry at all, so it self-healed only on reboot (`/run` is a
/// `RuntimeDirectory`) — and on a box nobody reboots, one click left a child
/// with no limits indefinitely, with the guardian's app still showing the last
/// pre-pause numbers as though they were live. Four hours is longer than any
/// genuine repair session and short enough that a forgotten pause is an
/// afternoon, not a term.
///
/// Re-issuing is one click in the Recovery tool, and re-issuing REFRESHES the
/// window (the flag file's mtime is what ages).
const PAUSE_MAX_SECS: i64 = 4 * 3600;

/// How far into the FUTURE a pause flag's mtime may sit before it stops being
/// clock skew and becomes a bogus stamp (03-G5).
///
/// An hour covers every ordinary way a stamp legitimately reads ahead of the
/// clock: a timezone-confused RTC read at boot, an NTP step that has not landed
/// yet, a filesystem mounted from a machine a few minutes fast.
const PAUSE_FUTURE_SLACK_SECS: i64 = 3600;

/// Why a pause flag is no longer in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseLapse {
    /// Older than [`PAUSE_MAX_SECS`] — the ordinary four-hour expiry.
    Expired,
    /// Stamped more than [`PAUSE_FUTURE_SLACK_SECS`] in the FUTURE (03-G5).
    FutureStamp,
}

/// Whether a pause flag whose mtime is `age_secs` old is still in force.
///
/// `age_secs` is SIGNED and that is the whole point: positive is a stamp in the
/// past, NEGATIVE is a stamp in the future, and `None` is an mtime that could
/// not be read at all.
///
/// 03-G5: this used to be computed with `SystemTime::elapsed()`, which returns
/// `Err` for a future mtime — collapsing "stamped next year" into the same
/// `None` as "unreadable", which is treated as a live pause. A pause flag
/// stamped in the future therefore never aged and never lapsed: `touch -d
/// "next year" /run/charter/paused` disabled enforcement until reboot. A stamp
/// that far ahead is not a pause somebody issued, it is a bogus stamp, and it
/// lapses.
///
/// An UNREADABLE mtime is still a LIVE pause. That is deliberate and unchanged:
/// silently re-freezing a box somebody is in the middle of repairing is the
/// worse of the two failure directions, and the next reboot clears it
/// regardless (`/run` is a `RuntimeDirectory`).
fn pause_lapse(age_secs: Option<i64>) -> Option<PauseLapse> {
    match age_secs {
        Some(a) if a > PAUSE_MAX_SECS => Some(PauseLapse::Expired),
        Some(a) if a < -PAUSE_FUTURE_SLACK_SECS => Some(PauseLapse::FutureStamp),
        _ => None,
    }
}

/// The STATUS a PAUSED device publishes for one child: last tick's payload,
/// re-stamped `now`, with `pausedByAdmin` set and nothing locked.
///
/// The numbers are deliberately frozen. They are the last ones enforcement
/// actually produced, and a pause means no enforcement pass ran to produce new
/// ones — so moving them would be inventing usage the device did not meter.
/// What DOES change is the two things that are no longer true: `locked` (the
/// pause thawed everything) and the timestamp.
///
/// Pure, so the freeze rule is tested without a relay.
fn paused_status(last: &charter_proto::StatusPayload, now: u64) -> charter_proto::StatusPayload {
    let mut cur = last.clone();
    cur.ts = now;
    cur.paused_by_admin = Some(true);
    // `thaw_all` has just run: nothing on this device is locked while the pause
    // is in force, and a `locked` that stayed true would have the guardian
    // looking at a lock screen that is not there.
    cur.locked = false;
    cur.lock_reason = None;
    cur
}

/// True while an admin has paused enforcement via the Recovery tool, with a
/// pause older than [`PAUSE_MAX_SECS`] — or stamped in the future — lapsing
/// here, once and loudly. The verdict itself is [`pause_lapse`].
///
/// The age is the flag file's mtime, so "re-issue the pause" is simply
/// "rewrite the flag", which is what the Recovery tool already does.
fn enforcement_paused() -> bool {
    let path = pause_flag_path();
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    // Signed seconds: `duration_since` succeeds for a past mtime and hands back
    // the forward distance in its error for a future one, which is exactly the
    // case `elapsed()` threw away.
    let age = meta
        .modified()
        .ok()
        .map(|m| match std::time::SystemTime::now().duration_since(m) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        });
    match pause_lapse(age) {
        None => true,
        Some(why) => {
            match why {
                PauseLapse::Expired => eprintln!(
                    "charterd: the recovery pause has been in force for over {}h — it has \
                     LAPSED and enforcement is resuming. Re-issue it from Recovery if the \
                     machine still needs it.",
                    PAUSE_MAX_SECS / 3600
                ),
                PauseLapse::FutureStamp => eprintln!(
                    "charterd: the recovery pause flag is stamped in the FUTURE — it cannot \
                     age out, so it is being treated as LAPSED and enforcement is resuming. \
                     Check this machine's clock, then re-issue the pause from Recovery if it \
                     is still needed."
                ),
            }
            let _ = std::fs::remove_file(&path);
            false
        }
    }
}

/// Make the box usable again: thaw every managed child's app.slice, drop the
/// running lock, and re-enable VT switching. The shared self-heal for startup
/// (crash recovery), a recovery pause, and the unit's ExecStopPost — a stuck
/// machine always becomes usable.
///
/// Known limitation (low): the sweep is scoped to the *current* roster, so a uid
/// that was frozen and then removed from `charter-managed` (or promoted to admin)
/// in the same session is not thawed here — that one account's apps stay frozen
/// until the user logs out (session teardown destroys `user@<uid>.service`) or
/// the box reboots. The parent/admin session and the rest of the machine remain
/// usable throughout.
async fn thaw_all(sys: &RealSystem, roster: &ManagedRoster, lock: &mut LockState) {
    for uid in roster.uids() {
        let slice = managed_freeze_target(uid);
        if is_valid_freeze_target(&slice) {
            let _ = sys.freezer().thaw(&slice).await;
        }
    }
    lock.kill();
    lock.frozen.clear();
    let _ = sys.vt().set_vt_switching(true).await;
    let thawed = lock.audio.thawed();
    if !thawed.is_empty() {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        for uid in thawed {
            resume_ward_audio(&passwd, uid);
        }
    }
}

/// Suspend a ward's sinks before their slice is frozen, so a playing card
/// does not loop its last buffer. Bounded to
/// [`crate::audio_hold::SUSPEND_BUDGET`]; no session is a quiet no-op.
async fn suspend_ward_audio(passwd: &str, uid: u32) {
    let Some(gid) = crate::audio_hold::primary_gid(passwd, uid) else {
        return;
    };
    if !std::path::Path::new(&crate::audio_hold::pulse_socket(uid)).exists() {
        return;
    }
    let deadline = std::time::Instant::now() + crate::audio_hold::SUSPEND_BUDGET;
    let _ = tokio::task::spawn_blocking(move || {
        crate::audio_hold::set_sinks_suspended(
            &crate::audio_hold::BoundedRunner,
            uid,
            gid,
            true,
            deadline,
        )
    })
    .await;
}

/// Resume a ward's sinks after a thaw, without holding up the tick.
fn resume_ward_audio(passwd: &str, uid: u32) {
    let Some(gid) = crate::audio_hold::primary_gid(passwd, uid) else {
        return;
    };
    if !std::path::Path::new(&crate::audio_hold::pulse_socket(uid)).exists() {
        return;
    }
    let deadline = std::time::Instant::now() + crate::audio_hold::SUSPEND_BUDGET;
    drop(tokio::task::spawn_blocking(move || {
        crate::audio_hold::set_sinks_suspended(
            &crate::audio_hold::BoundedRunner,
            uid,
            gid,
            false,
            deadline,
        )
    }));
}

/// Every locked tick: a playback stream still running for a frozen ward is
/// their sound server looping its buffer. The root-installed server is killed
/// (systemd restarts it after the thaw); any other owner is logged once.
async fn stop_looping_audio(locked: &[u32], log: &mut crate::escape_sweep::LogOnce) {
    if locked.is_empty() {
        return;
    }
    let locked = locked.to_vec();
    let found = tokio::task::spawn_blocking(move || {
        let proc_root = std::path::Path::new("/proc");
        let mut found = Vec::new();
        for ward in locked {
            for (verdict, f, killed) in crate::audio_hold::locked_tick(
                std::path::Path::new("/proc/asound"),
                proc_root,
                ward,
                |pid| {
                    (
                        crate::ancestry::read_exe_link(pid),
                        crate::ancestry::exe_owner_uid(pid),
                    )
                },
                |f| crate::proc_facts::kill_if_unchanged(proc_root, f),
            ) {
                found.push((ward, verdict, f.name, f.pid, killed));
            }
        }
        found
    })
    .await
    .unwrap_or_default();
    for (uid, verdict, name, pid, killed) in found {
        if !log.first(uid, &format!("audio:{name}")) {
            continue;
        }
        match (verdict, killed) {
            (crate::audio_hold::OwnerVerdict::Kill, true) => eprintln!(
                "charterd: stopped {name} (pid {pid}) looping sound for locked uid {uid}; \
                 it restarts after the thaw"
            ),
            _ => eprintln!(
                "charterd: {name} (pid {pid}) is still playing sound for locked uid {uid}; left alone"
            ),
        }
    }
}

/// The running on-display lock and the aftermath state that travels with it.
#[derive(Default)]
struct LockState {
    /// The spawned `charter-lock`, keyed by the locked child's uid.
    proc: Option<(u32, std::process::Child)>,
    /// Whether `proc` was spawned for a stand-down. A lock already up when the
    /// reason changes (a closed window, then a guardian's stand-down) must be
    /// replaced, or it keeps offering an ask that cannot help.
    proc_stood_down: bool,
    /// The "Ask for more time" environment `proc` was spawned with.
    proc_ask: Vec<(&'static str, String)>,
    /// Set when a running lock comes down (its session may have just died);
    /// cleared once the glass is confirmed on (or moved to) a live VT.
    vt_heal_pending: bool,
    /// Consecutive heal attempts that found NO live X anywhere. A greeter that
    /// has not reappeared after this many is not coming back by itself — see
    /// [`VT_HEAL_GIVE_UP_TICKS`].
    vt_heal_misses: u8,
    /// Display-manager restarts attempted for the CURRENT downed lock — see
    /// [`VT_HEAL_MAX_DM_RESTARTS`].
    vt_dm_restarts: u8,
    /// Which escaped processes have already been named in the journal.
    escape_log: crate::escape_sweep::LogOnce,
    /// Each ward's lock state as the audio hold last saw it.
    audio: crate::audio_hold::AudioEdges,
    /// Set by the running lock once it holds the keyboard and pointer,
    /// cleared when it reports losing them.
    holding: Arc<std::sync::atomic::AtomicBool>,
    /// Set when the running lock reports it could not break another
    /// client's grab: only then may the slice be thawed to free the input.
    break_failed: Arc<std::sync::atomic::AtomicBool>,
    /// The display and VT the last lock was drawn on (kept after it goes,
    /// for the console sweep and the stranded-VT heal).
    display: Option<String>,
    vt: Option<u32>,
    /// Console-sweep problems already named in the journal.
    sweep_log: crate::escape_sweep::LogOnce,
    /// When a lock that cannot take the input may next be helped.
    rescue: GrabRescue,
    /// Wards whose slice this daemon has frozen (as last applied).
    frozen: std::collections::BTreeSet<u32>,
}

/// Usage is not charged while the ward is frozen by charterd's own lock.
fn charge_while_frozen(
    activity: charter_schedule::Activity,
    frozen: bool,
) -> charter_schedule::Activity {
    if frozen {
        charter_schedule::Activity::FrozenByCharter
    } else {
        activity
    }
}

/// The lines `charter-lock` writes to stdout: it holds the input; it lost
/// it (and is taking it back); breaking another client's grab failed.
const LOCK_HOLDING_LINE: &str = "holding-input";
const LOCK_LOST_LINE: &str = "lost-input";
const LOCK_BREAK_FAILED_LINE: &str = "break-failed";

/// How long a freshly spawned lock gets to take the input before the freeze.
/// The lock breaks another client's grab after 1 s, so this is enough; with
/// the sound suspend's 1.5 s it keeps everything the ward could stall before
/// the freeze to about 3 s.
const LOCK_HOLD_WAIT: Duration = Duration::from_millis(1500);

/// How long a rescue thaws the slice for the lock to take the input.
const RESCUE_THAW: Duration = Duration::from_millis(500);

/// Read the lock's reports until it exits, keeping the holding and
/// break-failed flags current.
fn watch_lock_reports(
    out: std::process::ChildStdout,
    holding: &std::sync::atomic::AtomicBool,
    break_failed: &std::sync::atomic::AtomicBool,
) {
    use std::io::BufRead as _;
    use std::sync::atomic::Ordering::SeqCst;
    for line in std::io::BufReader::new(out).lines() {
        match line.as_deref().map(str::trim) {
            Ok(LOCK_HOLDING_LINE) => {
                break_failed.store(false, SeqCst);
                holding.store(true, SeqCst);
            }
            Ok(LOCK_LOST_LINE) => holding.store(false, SeqCst),
            Ok(LOCK_BREAK_FAILED_LINE) => break_failed.store(true, SeqCst),
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

/// Poll the lock's holding flag for up to `limit`.
async fn wait_for_hold(lock: &LockState, limit: Duration) {
    let until = std::time::Instant::now() + limit;
    while !lock.holding.load(std::sync::atomic::Ordering::SeqCst)
        && std::time::Instant::now() < until
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Back-off between rescues of a lock that cannot take the input: each thaw
/// lets the ward's apps run for [`RESCUE_THAW`], so a grab held on purpose
/// must not buy a steady share of unfrozen time.
#[derive(Default)]
struct GrabRescue {
    next: Option<std::time::Instant>,
    gap: Duration,
}

impl GrabRescue {
    const FIRST: Duration = Duration::from_secs(4);
    const MAX: Duration = Duration::from_secs(60);

    fn due(&self, now: std::time::Instant) -> bool {
        self.next.is_none_or(|t| now >= t)
    }

    /// Record a rescue at `now`; the next waits twice as long, up to a minute.
    fn record(&mut self, now: std::time::Instant) {
        self.gap = if self.gap.is_zero() {
            Self::FIRST
        } else {
            (self.gap * 2).min(Self::MAX)
        };
        self.next = Some(now + self.gap);
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// What to do about the running lock on a locked tick.
#[derive(Debug, PartialEq, Eq)]
enum HoldStep {
    /// It holds input: VT switching may go off.
    LockVt,
    /// It is up, cannot take input and could not break the other grab:
    /// thaw briefly so the grabbing app can let go.
    Rescue,
    /// Leave VT switching on and wait.
    Wait,
}

/// VT switching is disabled only once a lock reports it holds input. A thaw
/// is the last resort: only for a lock that has reported that breaking the
/// other grab failed, and when the back-off allows.
fn hold_step(alive: bool, holding: bool, break_failed: bool, rescue_due: bool) -> HoldStep {
    match (alive, holding, break_failed, rescue_due) {
        (true, true, _, _) => HoldStep::LockVt,
        (true, false, true, true) => HoldStep::Rescue,
        _ => HoldStep::Wait,
    }
}

/// Thaw the ward's slice for at most [`RESCUE_THAW`] so whichever of their
/// apps holds the grab can let go and the lock can take it, then refreeze.
async fn rescue_grab(sys: &RealSystem, uid: u32, lock: &mut LockState) {
    lock.rescue.record(std::time::Instant::now());
    let slice = managed_freeze_target(uid);
    if !is_valid_freeze_target(&slice) || !sys.freezer().exists(&slice).await {
        return;
    }
    eprintln!("charterd: the lock cannot take the input for uid {uid}; thawing briefly to let it");
    let _ = sys.freezer().thaw(&slice).await;
    wait_for_hold(lock, RESCUE_THAW).await;
    if let Err(e) = sys.freezer().freeze(&slice).await {
        eprintln!("charterd: refreeze {slice} failed: {e}");
    }
}

impl LockState {
    /// Kill + reap the running lock, if any; reports whether one was up.
    fn kill(&mut self) -> bool {
        self.holding = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.break_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match self.proc.take() {
            Some((_, mut old)) => {
                let _ = old.kill();
                let _ = old.wait();
                true
            }
            None => false,
        }
    }
}

/// How many consecutive no-X-anywhere heals to tolerate before restarting the
/// display manager. At the 2s fast tick that is ~10 seconds.
///
/// Sized to be safely past a normal greeter respawn while still short enough
/// that nobody concludes the machine is dead. Robin's laptop sat black for over
/// three minutes on 2026-07-27 and the only way out anyone found was the power
/// button.
const VT_HEAL_GIVE_UP_TICKS: u8 = 5;

/// Whether a run of no-X-anywhere heals has gone on long enough that the
/// greeter is not coming back by itself.
fn should_restart_dm(misses: u8) -> bool {
    misses >= VT_HEAL_GIVE_UP_TICKS
}

/// How many display-manager restarts to attempt for one downed lock before
/// conceding. Each attempt only fires after another [`VT_HEAL_GIVE_UP_TICKS`]
/// of misses, so this bounds the storm on a box where the restart cannot work
/// (no `display-manager` alias, wedged unit) at a few tries — not one every
/// ~10s all night.
const VT_HEAL_MAX_DM_RESTARTS: u8 = 3;

/// Whether the heal stays armed after a display-manager restart attempt. A
/// FAILED restart must not clear it — that silently recreates the permanent
/// black screen the restart exists to fix — but at the cap we concede rather
/// than storm.
fn heal_stays_armed(restart_ok: bool, restarts: u8) -> bool {
    !restart_ok && restarts < VT_HEAL_MAX_DM_RESTARTS
}

/// Ask the display manager to bring a greeter back.
///
/// The last resort when a locked session has ended and no X server exists
/// ANYWHERE — not the "parked on a dead VT" case [`heal_stranded_vt`] handles,
/// but "there is nothing to switch TO". Losing the greeter leaves a black
/// screen with a cursor and no keyboard route out, so a DM restart (which costs
/// a greeter nobody is logged into) is unambiguously the lesser harm.
async fn restart_display_manager() -> bool {
    eprintln!("charterd: no X anywhere after the lock came down — restarting the display manager");
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(|| {
            Command::new("systemctl")
                .args(["restart", "display-manager"])
                .status()
        }),
    )
    .await;
    match out {
        Ok(Ok(Ok(st))) if st.success() => true,
        Ok(Ok(Ok(st))) => {
            eprintln!("charterd: display-manager restart exited {st}");
            false
        }
        Ok(Ok(Err(e))) => {
            eprintln!("charterd: display-manager restart failed: {e}");
            false
        }
        Ok(Err(e)) => {
            eprintln!("charterd: display-manager restart task failed: {e}");
            false
        }
        // A wedged unit can block `systemctl restart` for 90s+; the abandoned
        // thread lingers but the enforcement loop must not.
        Err(_) => {
            eprintln!("charterd: display-manager restart timed out");
            false
        }
    }
}

/// Outcome of a stranded-VT check (see [`heal_stranded_vt`]).
#[derive(Debug, PartialEq, Eq)]
enum VtHeal {
    /// The foreground VT has a live X server — nothing to do.
    Healthy,
    /// The display was parked on a dead VT; we switched it to a live X.
    Switched,
    /// No live X server exists yet to switch to — try again next tick.
    NoTarget,
}

/// The `vtN` argument of an Xorg argv, as a bare VT number.
fn vt_from_xorg_args(args: &[String]) -> Option<u32> {
    args.iter().find_map(|a| a.strip_prefix("vt")?.parse().ok())
}

/// Whether the console in front is stranded: no live X on it, and it is the
/// VT the lock was on (any VT when that is unknown, as before).
fn is_stranded(foreground: Option<u32>, lock_vt: Option<u32>, xorg_vts: &[u32]) -> bool {
    if foreground.is_some_and(|n| xorg_vts.contains(&n)) {
        return false;
    }
    match lock_vt {
        Some(vt) => foreground == Some(vt),
        None => true,
    }
}

/// The VT of the trusted X server serving `display`.
fn xorg_vt_for_display(display: &str) -> Option<u32> {
    xorg_processes()
        .iter()
        .find(|args| args.iter().any(|a| a == display))
        .and_then(|args| vt_from_xorg_args(args))
}

/// `loginctl` with a hard 2 s timeout (a wedged logind must never stall the
/// tick); `Err` names what went wrong.
fn loginctl_out(args: &[&str]) -> Result<String, String> {
    let out = Command::new("timeout")
        .arg("2")
        .arg("loginctl")
        .args(args)
        .output()
        .map_err(|e| format!("loginctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "loginctl {}: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A ward's logind sessions. A ward who is not logged in at all has none.
fn ward_sessions(uid: u32) -> Result<Vec<crate::ward_sessions::SessionFacts>, String> {
    let uid_s = uid.to_string();
    let ids = match loginctl_out(&["show-user", &uid_s, "--property=Sessions", "--value"]) {
        Ok(ids) => ids,
        Err(e) if e.contains("not logged in") || e.contains("No such") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["show-session"];
    args.extend(ids);
    let props: Vec<String> = crate::ward_sessions::PROPERTIES
        .iter()
        .map(|p| format!("--property={p}"))
        .collect();
    args.extend(props.iter().map(String::as_str));
    loginctl_out(&args).map(|out| crate::ward_sessions::parse_show_session(&out))
}

/// End every local login session of a locked ward other than the one the
/// lock is drawn on, then bring the display back to the lock if it was
/// showing one of them. Errors are logged and the next tick tries again;
/// none of them ever unlocks anything.
async fn end_ward_consoles(sys: &RealSystem, wards: &[u32], lock: &mut LockState) {
    if wards.is_empty() {
        return;
    }
    let wards = wards.to_vec();
    let display_vt = lock.vt;
    let (ended, problems, foreground, xorg_vts) = tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new("/sys/fs/cgroup");
        let mut ended = Vec::new();
        let mut problems = Vec::new();
        let xorg_vts: Vec<u32> = xorg_processes()
            .iter()
            .filter_map(|a| vt_from_xorg_args(a))
            .collect();
        for uid in wards {
            let sessions = match ward_sessions(uid) {
                Ok(s) => s,
                Err(e) => {
                    problems.push((uid, format!("listing sessions: {e}")));
                    continue;
                }
            };
            for s in crate::ward_sessions::sessions_to_end(&sessions, uid, &xorg_vts) {
                match crate::ward_sessions::end_session(root, uid, s) {
                    Ok(()) => ended.push((uid, s.clone())),
                    Err(e) => problems.push((uid, format!("ending session {}: {e}", s.id))),
                }
            }
        }
        let foreground = std::fs::read_to_string("/sys/class/tty/tty0/active")
            .ok()
            .and_then(|t| crate::ward_sessions::vt_of_tty(&t));
        (ended, problems, foreground, xorg_vts)
    })
    .await
    .unwrap_or_default();
    for (uid, what) in problems {
        if lock.sweep_log.first(uid, &what) {
            eprintln!("charterd: console sweep for locked uid {uid}: {what}; retrying each tick");
        }
    }
    for (uid, s) in &ended {
        let place = if s.tty.is_empty() {
            format!("vt{}", s.vtnr)
        } else {
            s.tty.clone()
        };
        eprintln!(
            "charterd: ended login session {} ({place}) of locked uid {uid}",
            s.id
        );
    }
    let ended_vts: Vec<u32> = ended
        .iter()
        .map(|(_, s)| s.vtnr)
        .filter(|v| *v > 0)
        .collect();
    if let Some(vt) =
        crate::ward_sessions::bring_back_to(foreground, &ended_vts, display_vt, &xorg_vts)
    {
        eprintln!("charterd: bringing the display back to the lock on vt{vt}");
        // VT_ACTIVATE is refused while switching is locked; the hold step
        // that follows locks it again if the lock holds the input.
        let _ = sys.vt().set_vt_switching(true).await;
        let _ = sys.vt().activate_vt(vt).await;
    }
}

/// Un-strand the console after the lock comes down.
///
/// When the locked child logs out via the panel, their X server dies and
/// LightDM starts a greeter on another VT — but its VT switch fails because we
/// still hold the VT lock at that instant (nothing retries it), leaving the
/// glass parked on the dead session's black VT. Once switching is re-enabled,
/// detect that state (foreground VT has no live Xorg) and switch to a VT that
/// does.
///
/// Only the lock's own VT counts as stranded: a text console someone switched
/// to on purpose (an administrator logging in) is left where it is.
async fn heal_stranded_vt(sys: &RealSystem, lock_vt: Option<u32>) -> VtHeal {
    // The kernel console read (/sys) and the live-Xorg VT scan (/proc) are both
    // synchronous — run them together on the blocking pool so this heal check
    // never occupies the async worker.
    let (active, vts) = tokio::task::spawn_blocking(|| {
        let active = std::fs::read_to_string("/sys/class/tty/tty0/active")
            .ok()
            .map(|s| s.trim().to_string());
        let vts: Vec<u32> = xorg_processes()
            .iter()
            .filter_map(|args| vt_from_xorg_args(args))
            .collect();
        (active, vts)
    })
    .await
    // B6: `None` = no answer this tick, never a panic out of the loop. A
    // probe that blew up is indistinguishable, here, from a greeter that is
    // not up yet — and the next tick is two seconds away.
    .unwrap_or((None, Vec::new()));
    let active = match active {
        Some(s) => s,
        None => return VtHeal::Healthy, // no VT console (headless) — nothing to heal
    };
    if vts.is_empty() {
        return VtHeal::NoTarget; // greeter X not up yet
    }
    if !is_stranded(crate::ward_sessions::vt_of_tty(&active), lock_vt, &vts) {
        return VtHeal::Healthy;
    }
    let target = vts[0];
    eprintln!("charterd: display stranded on dead {active} — switching to vt{target}");
    let _ = sys.vt().activate_vt(target).await;
    VtHeal::Switched
}

/// The child-facing title/detail for a locked child. The level-state
/// `decision.reason` is authoritative — the `ShowLock` effect fires only on
/// the lock EDGE, and the panel usually spawns ticks later (when the child
/// becomes foreground), so relying on the effect showed the generic fallback.
fn lock_text(d: &ChildDecision) -> (&'static str, &'static str) {
    match lock_reason_of(d) {
        Some(reason) => lock_message(reason),
        None => ("Time's up", "Access is paused."),
    }
}

/// Why this child is locked: the level-state reason, else the lock edge's.
fn lock_reason_of(d: &ChildDecision) -> Option<charter_schedule::LockReason> {
    if let Some(reason) = d.reason {
        return Some(reason);
    }
    d.effects.iter().find_map(|e| match e {
        EnforcerEffect::ShowLock(reason) => Some(*reason),
        _ => None,
    })
}

/// Whether the lock already running is the right one for this child now: the
/// same child, and showing the same kind of wall. A stand-down card and an
/// ordinary one differ (no ask, other words), so a flip either way replaces the
/// running card; the freeze holds throughout. So does a change to what its
/// "Ask for more time" offers (a guardian added or removed a named time), or
/// the ward would pick a choice that no longer exists.
fn running_lock_is_current(
    running: (u32, bool, &[(&'static str, String)]),
    uid: u32,
    stood_down: bool,
    ask_env: &[(&'static str, String)],
) -> bool {
    let (running_uid, running_stood_down, running_ask) = running;
    running_uid == uid && running_stood_down == stood_down && running_ask == ask_env
}

/// The environment that turns on the lock panel's "Ask for more time", as
/// `(name, value)` pairs: empty unless a guardian is paired, the child has a
/// login name, and the lock is NOT a stand-down (no grant can lift one, so the
/// button would contradict "talk to them to come back on"). With named times,
/// the panel also offers a type: ids are `[a-z0-9-]` and labels are the
/// guardian's text, so tab/newline-separated lines with those characters
/// stripped from the label.
fn lock_ask_env(
    paired: bool,
    stood_down: bool,
    user: Option<&str>,
    ask: Option<&LockAsk>,
) -> Vec<(&'static str, String)> {
    let (true, false, Some(user)) = (paired, stood_down, user) else {
        return Vec::new();
    };
    let mut env = vec![
        ("CHARTER_LOCK_CAN_ASK", "1".to_string()),
        ("CHARTER_LOCK_USER", user.to_string()),
    ];
    if let Some((choices, default)) = ask {
        let lines: Vec<String> = choices
            .iter()
            .map(|(id, label)| {
                let label: String = label
                    .chars()
                    .map(|c| if c == '\t' || c == '\n' { ' ' } else { c })
                    .collect();
                format!("{id}\t{label}")
            })
            .collect();
        env.push(("CHARTER_LOCK_ASK_TIMES", lines.join("\n")));
        env.push(("CHARTER_LOCK_ASK_DEFAULT", default.clone()));
    }
    env
}

/// Whether `uid`'s lock may offer "Ask for more time": paired, and the
/// pairing is bound to this ward.
fn may_ask(paired: bool, bound: Option<u32>, uid: u32) -> bool {
    paired && bound == Some(uid)
}

/// Which ward an approved extension credits: the uid recorded as asking when
/// that is a lockable ward, else (an older record) the pairing's ward.
fn credit_uid(recorded: Option<u32>, lockable: impl Fn(u32) -> bool, bound: u32) -> u32 {
    recorded.filter(|u| lockable(*u)).unwrap_or(bound)
}

/// A guardian's stand-down is the one lock no ask can lift (the cap applies
/// after every pool), so its card offers no "Ask for more time", in any time.
fn is_stand_down(d: &ChildDecision) -> bool {
    lock_reason_of(d) == Some(charter_schedule::LockReason::StandDown)
}

/// Unambiguous 32-char challenge alphabet (no `I`/`O`, no `0`/`1`) so a shown
/// challenge is easy to read aloud. Exactly 32 chars means a random byte maps to
/// one character with a clean `% 32`.
const CHALLENGE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Map raw bytes to challenge characters via [`CHALLENGE_ALPHABET`]. Pure, so
/// the byte→char mapping is deterministically unit-tested.
fn challenge_from_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| CHALLENGE_ALPHABET[(*b as usize) % 32] as char)
        .collect()
}

/// A fresh 4-character offline-unlock challenge from 4 CSPRNG bytes
/// (`/dev/urandom`). `None` if the draw fails — the caller then omits the
/// challenge entirely rather than ship a predictable one (the lock keeps its
/// device-only escape).
fn random_challenge() -> Option<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 4];
    let mut f = std::fs::File::open("/dev/urandom").ok()?;
    f.read_exact(&mut bytes).ok()?;
    Some(challenge_from_bytes(&bytes))
}

/// Everything the lock/notify spawn paths read but never mutate: the identity
/// DB, the lock binary, each locked child's panel schedule/usage block, whether
/// a guardian is paired (offers the panel's "Ask for more time"), and — when
/// paired — the guardian↔machine conversation key the offline-unlock challenge
/// is answered against.
/// §Times: one locked child's ask choices — `(id, label)` pairs, Free time
/// first — and the id offered first.
type LockAsk = (Vec<(String, String)>, String);

struct LockSpawnCtx<'a> {
    passwd: &'a str,
    lock_bin: &'a str,
    infos: &'a std::collections::BTreeMap<u32, crate::lock_info::LockInfo>,
    /// §Times: per locked child, the kinds of time "Ask for more time" may
    /// name as `(id, label)` (Free time first) and the default id. Absent for
    /// a child with no named time — the ask stays untyped, as before.
    asks: &'a std::collections::BTreeMap<u32, LockAsk>,
    paired: bool,
    /// The ward the pairing is bound to: the only one offered "Ask for more
    /// time" (another child's ask would reach the guardian in their name).
    ask_uid: Option<u32>,
    /// `Some` (paired) → derive a per-lock challenge + expected code and hand
    /// both to `charter-lock`; `None` (device-only) → no offline unlock.
    ///
    /// Borrowed rather than copied: the owner is a [`zeroize::Zeroizing`] in
    /// [`run`], and copying it out per tick would scatter plaintext copies of
    /// the key that nothing wipes. This is the key that answers every offline
    /// unlock on the device — it must live in exactly one place and be wiped
    /// when that place drops.
    unlock_conv_key: Option<&'a [u8; 32]>,
}

/// SIGKILL every process of a locked ward that runs outside their slice and
/// that charterd did not start (see [`crate::escape_sweep`]), on the blocking
/// pool. Each kill re-checks the process through a pidfd first.
async fn kill_escapees(locked: &[u32], log: &mut crate::escape_sweep::LogOnce) {
    if locked.is_empty() {
        return;
    }
    let locked = locked.to_vec();
    let (killed, bounded) = tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new("/proc");
        let warden = crate::escape_sweep::Warden::current();
        crate::escape_sweep::sweep_until_quiet(
            root,
            &locked,
            &warden,
            crate::escape_sweep::MAX_PASSES,
            crate::escape_sweep::PASS_BUDGET,
            |f| crate::proc_facts::kill_if_unchanged(root, f),
        )
    })
    .await
    .unwrap_or_default();
    if bounded {
        eprintln!(
            "charterd: a locked child's processes outside their session were still appearing \
             after {} sweeps ({} killed this tick); the next tick continues",
            crate::escape_sweep::MAX_PASSES,
            killed.len()
        );
    }
    for (uid, name, pid) in killed {
        if log.first(uid, &name) {
            eprintln!(
                "charterd: killed {name} (pid {pid}), run by locked uid {uid} outside their session; \
                 further kills of it are not logged"
            );
        }
    }
}

/// Spawn the lock for `d` unless the right one is already running. Returns
/// whether a new lock was spawned.
async fn ensure_lock(ctx: &LockSpawnCtx<'_>, d: &ChildDecision, lock: &mut LockState) -> bool {
    let passwd = ctx.passwd;
    let lock_bin = ctx.lock_bin;
    let lock_infos = ctx.infos;
    let stood_down = is_stand_down(d);
    let ask_env = lock_ask_env(
        may_ask(ctx.paired, ctx.ask_uid, d.uid),
        stood_down,
        user_for_uid(passwd, d.uid).as_deref(),
        ctx.asks.get(&d.uid),
    );
    let already = match lock.proc.as_mut() {
        Some((u, c))
            if running_lock_is_current(
                (*u, lock.proc_stood_down, &lock.proc_ask),
                d.uid,
                stood_down,
                &ask_env,
            ) =>
        {
            c.try_wait().map(|w| w.is_none()).unwrap_or(false)
        }
        _ => false,
    };
    if !already {
        lock.kill();
        let (title, detail) = lock_text(d);
        // The schedule/usage block: a computed "come back at …" detail
        // beats the static reason line, and the week's hours render
        // beneath it (the child's "when can I go on next?").
        let info = lock_infos.get(&d.uid);
        // A dormant device overrides the HEADLINE too, not just the
        // reason: it locks as `Schedule` (the grant routing needs that)
        // but has no allowed hours to be outside of.
        let title = info
            .and_then(|i| i.title.as_deref())
            .unwrap_or(title)
            .to_string();
        let detail = info
            .and_then(|i| i.detail.as_deref())
            .unwrap_or(detail)
            .to_string();
        let lines = info.map(|i| i.lines.join("\n")).unwrap_or_default();
        // Resolve the locked child's REAL display + X credentials from
        // their live session (DM-agnostic). Fall back to CHARTER_DISPLAY /
        // ~/.Xauthority only if the session env is unreadable.
        let (display, session_xauth) = match tokio::task::spawn_blocking(active_session_x)
            .await
            .ok()
            .flatten()
        {
            Some((disp, xa)) => (disp, xa),
            None => (
                std::env::var("CHARTER_DISPLAY").unwrap_or_else(|_| ":0".into()),
                None,
            ),
        };
        let mut cmd = Command::new(lock_bin);
        cmd.env("DISPLAY", &display)
            .env("CHARTER_LOCK_UID", d.uid.to_string())
            .env("CHARTER_LOCK_TITLE", title)
            .env("CHARTER_LOCK_DETAIL", detail)
            .env("CHARTER_LOCK_LINES", lines);
        // Paired only: the panel's "Ask for more time" (the request
        // publishes via `charter ask-for-more` run AS the child, so
        // the CLI's dimension routing reads the child's own time-left).
        // Never on a stand-down: no grant can lift it, so the button
        // would contradict "talk to them to come back on". The
        // guardian-code unlock below is a separate path and stays.
        for (key, value) in &ask_env {
            cmd.env(key, value);
        }
        // Offline guardian unlock (paired only): a FRESH per-lock
        // CHALLENGE the guardian answers in Kintrinsic. Derive the
        // EXPECTED 8-digit code from the guardian↔machine conversation
        // key and hand both to the lock; the lock compares the typed
        // code (constant-time) and pauses on a match — no network, no
        // clock, no memorized secret. A fresh challenge per lock means a
        // shoulder-surfed code never carries to the next lockout. If
        // entropy is momentarily unavailable we omit it, so the lock
        // falls back to its device-only escape (never a predictable
        // challenge).
        if let Some(conv_key) = ctx.unlock_conv_key {
            if let Some(challenge) = random_challenge() {
                let expected = charter_crypto::unlock::unlock_code(conv_key, &challenge);
                cmd.env("CHARTER_LOCK_CHALLENGE", &challenge)
                    .env("CHARTER_LOCK_UNLOCK_EXPECT", expected);
            }
        }
        // Prefer the display's own Xorg `-auth` cookie (root-readable,
        // always valid); fall back to the session env, then ~/.Xauthority.
        // Resolving the Xorg `-auth` cookie scans /proc — off the
        // executor too (`display` is cloned into the closure).
        let display_for_auth = display.clone();
        let xorg_auth =
            tokio::task::spawn_blocking(move || xorg_auth_for_display(&display_for_auth))
                .await
                .ok()
                .flatten();
        let xauth = xorg_auth
            .or(session_xauth)
            .or_else(|| home_for_uid(passwd, d.uid).map(|h| format!("{h}/.Xauthority")));
        if let Some(xa) = xauth {
            cmd.env("XAUTHORITY", xa);
        }
        // The lock reports on stdout once it holds the keyboard and
        // pointer; until then VT switching stays on.
        cmd.stdout(std::process::Stdio::piped());
        if let Ok(mut child) = cmd.spawn() {
            let holding = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let break_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if let Some(out) = child.stdout.take() {
                let (h, b) = (Arc::clone(&holding), Arc::clone(&break_failed));
                std::thread::spawn(move || watch_lock_reports(out, &h, &b));
            }
            lock.proc = Some((d.uid, child));
            lock.proc_stood_down = stood_down;
            lock.proc_ask = ask_env;
            lock.holding = holding;
            lock.break_failed = break_failed;
            let for_vt = display.clone();
            lock.vt = tokio::task::spawn_blocking(move || xorg_vt_for_display(&for_vt))
                .await
                .ok()
                .flatten();
            lock.display = Some(display);
            return true;
        }
    }
    false
}

/// Apply each child's freeze/thaw to **their** app.slice, and show/kill the
/// fullscreen lock for the active (foreground) child when they're locked —
/// targeting that child's display so the lock draws on their session. `lock`
/// holds the running lock process (keyed by uid) across ticks.
async fn apply_child_decisions(
    sys: &RealSystem,
    decisions: &[ChildDecision],
    ctx: &LockSpawnCtx<'_>,
    roster: &ManagedRoster,
    lock: &mut LockState,
    show_lock: bool,
) {
    let passwd = ctx.passwd;
    let active_locked: Option<&ChildDecision> = decisions
        .iter()
        .rfind(|d| roster.is_lockable(d.uid) && d.active && d.locked);
    // Before any lock is spawned, and every locked tick after: nothing of a
    // locked ward's may run outside their frozen slice (a cron job could
    // otherwise close the lock or hold the input grab).
    let locked_wards: Vec<u32> = decisions
        .iter()
        .filter(|d| d.locked && d.uid != 0 && roster.is_lockable(d.uid))
        .map(|d| d.uid)
        .collect();
    kill_escapees(&locked_wards, &mut lock.escape_log).await;
    // Silence each ward's sound before the freeze lands on it, and give it
    // back after a thaw.
    for d in decisions.iter().filter(|d| roster.is_lockable(d.uid)) {
        match lock.audio.observe(d.uid, d.locked) {
            crate::audio_hold::AudioStep::Suspend => suspend_ward_audio(passwd, d.uid).await,
            crate::audio_hold::AudioStep::Resume => resume_ward_audio(passwd, d.uid),
            crate::audio_hold::AudioStep::Nothing => {}
        }
    }
    // Bring the lock up, painted, BEFORE the freeze: an app frozen while it
    // holds a grab (an open menu, a captured mouse) can never release it, and
    // the lock could then never take the input. Wait a bounded time for it to
    // report that it holds input, then freeze anyway.
    if show_lock {
        if let Some(d) = active_locked {
            if ensure_lock(ctx, d, lock).await {
                wait_for_hold(lock, LOCK_HOLD_WAIT).await;
            }
        }
    }
    for d in decisions {
        // Defense-in-depth: only ever freeze/lock a charter-managed CHILD — never
        // the parent/admin/root/system (the policy list is already roster-filtered;
        // this guards the apply path too). Composes with is_valid_freeze_target.
        if !roster.is_lockable(d.uid) {
            continue;
        }
        let slice = managed_freeze_target(d.uid);
        // Reconcile the freeze slice to the child's CURRENT locked state every
        // tick (level-triggered), gated on the slice existing. The enforcer's
        // Freeze/Thaw *effects* are edge-triggered: a Freeze fires once when the
        // child crosses into "locked", and if that apply fails because the child
        // is not logged in yet (no cgroup slice) the edge is consumed and never
        // re-emitted — the child would then run unfrozen once they DO log in.
        // Reconciling on `d.locked` re-applies as soon as the slice appears, and
        // skipping an absent slice avoids erroring on a not-logged-in child.
        // Re-applying the same state is a kernel no-op, so this never thrashes.
        if is_valid_freeze_target(&slice) {
            match reconcile_freeze(d.locked, sys.freezer().exists(&slice).await) {
                Some(FreezeAction::Freeze) => match sys.freezer().freeze(&slice).await {
                    Ok(_) => {
                        lock.frozen.insert(d.uid);
                    }
                    Err(e) => {
                        lock.frozen.remove(&d.uid);
                        eprintln!("charterd: freeze {slice} failed: {e}");
                    }
                },
                Some(FreezeAction::Thaw) => {
                    lock.frozen.remove(&d.uid);
                    if let Err(e) = sys.freezer().thaw(&slice).await {
                        eprintln!("charterd: thaw {slice} failed: {e}");
                    }
                }
                // no live session -> nothing to freeze (not an error)
                None => {
                    lock.frozen.remove(&d.uid);
                }
            }
        }
        for eff in &d.effects {
            if let EnforcerEffect::Warn(level) = eff {
                let (display, _) = tokio::task::spawn_blocking(active_session_x)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| {
                        (
                            std::env::var("CHARTER_DISPLAY").unwrap_or_else(|_| ":0".into()),
                            None,
                        )
                    });
                let body = match level {
                    WarnLevel::Ten => "10 minutes left",
                    WarnLevel::One => "1 minute left — save your game",
                };
                notify_child(
                    passwd,
                    d.uid,
                    &display,
                    "Kintrinsic — time's almost up",
                    body,
                );
            }
        }
    }

    stop_looping_audio(&locked_wards, &mut lock.escape_log).await;

    // FreezeOnly (show_lock=false): freeze/thaw is applied above, but the lock
    // screen + VT lock are never driven.
    if !show_lock {
        return;
    }

    // A locked ward's login on another console is ended every tick, before
    // VT switching is settled below, so a way out for the administrator is
    // never a way round the lock for the ward.
    end_ward_consoles(sys, &locked_wards, lock).await;

    match active_locked {
        Some(d) => {
            let alive = lock
                .proc
                .as_mut()
                .is_some_and(|(_, c)| matches!(c.try_wait(), Ok(None)));
            let holding = lock.holding.load(std::sync::atomic::Ordering::SeqCst);
            let break_failed = lock.break_failed.load(std::sync::atomic::Ordering::SeqCst);
            match hold_step(
                alive,
                holding,
                break_failed,
                lock.rescue.due(std::time::Instant::now()),
            ) {
                HoldStep::LockVt => {
                    lock.rescue.reset();
                    let _ = sys.vt().set_vt_switching(false).await;
                }
                HoldStep::Rescue => {
                    rescue_grab(sys, d.uid, lock).await;
                    let held = lock.holding.load(std::sync::atomic::Ordering::SeqCst);
                    let _ = sys.vt().set_vt_switching(!held).await;
                }
                // No lock holding input: VT switching stays on, so a console
                // is always a way out of a screen nobody can use (the ward's
                // own logins there are ended above).
                HoldStep::Wait => {
                    let _ = sys.vt().set_vt_switching(true).await;
                }
            }
        }
        None => {
            lock.rescue.reset();
            if lock.kill() {
                // A lock was up last tick: its session may have just ended,
                // stranding the glass on a dead VT (see heal_stranded_vt).
                lock.vt_heal_pending = true;
                lock.vt_heal_misses = 0;
                lock.vt_dm_restarts = 0;
            }
            // Always FIRST: while the VT lock is held the display manager cannot
            // claim a VT for a greeter, so a session that ends under it takes
            // the whole display with it.
            let _ = sys.vt().set_vt_switching(true).await;
            if lock.vt_heal_pending {
                match heal_stranded_vt(sys, lock.vt).await {
                    VtHeal::NoTarget => {
                        lock.vt_heal_misses = lock.vt_heal_misses.saturating_add(1);
                        // Say it ONCE. The silent retry is why a black screen
                        // left no trace in the journal at all.
                        if lock.vt_heal_misses == 1 {
                            eprintln!(
                                "charterd: lock came down but no live X yet — waiting for a greeter"
                            );
                        }
                        if should_restart_dm(lock.vt_heal_misses) {
                            lock.vt_dm_restarts = lock.vt_dm_restarts.saturating_add(1);
                            let ok = restart_display_manager().await;
                            if heal_stays_armed(ok, lock.vt_dm_restarts) {
                                // Failed with retries left: stay armed, wait
                                // out another round of misses. Clearing here
                                // is how the black screen went permanent.
                                lock.vt_heal_misses = 0;
                            } else {
                                if !ok {
                                    eprintln!(
                                        "charterd: display manager would not restart after {} tries — giving up on this heal",
                                        lock.vt_dm_restarts
                                    );
                                }
                                lock.vt_heal_pending = false;
                                lock.vt_heal_misses = 0;
                                lock.vt_dm_restarts = 0;
                            }
                        }
                    }
                    _ => {
                        lock.vt_heal_pending = false;
                        lock.vt_heal_misses = 0;
                    }
                }
            }
        }
    }
}

/// SIGTERM every process owned by a managed child whose exec / flatpak identity
/// matches one of that child's currently-blocked `pkg`s (the guardian's
/// `appRules` clause, evaluated for `now`). Linux has no clean per-app suspend
/// primitive, so terminating the process is the tractable mechanism: a blocked
/// or out-of-hours app cannot stay open, and a relaunch is terminated again on
/// the next tick.
///
/// A full `/proc` sweep, so it runs on the blocking pool (via `spawn_blocking`
/// in the caller). STRICTLY child-scoped, defense-in-depth like
/// `is_lockable`/`is_valid_freeze_target`: a process is a candidate ONLY when
/// `/proc/<pid>` is owned by a uid present in `blocked_by_uid` (the owner uid is
/// re-read here from the `/proc` entry, never trusted from elsewhere), so root
/// and every other user's processes are untouchable. The `blocked_by_uid` map
/// is already filtered to managed, lockable children by the caller. SIGTERM is
/// best-effort (a failed signal is never fatal) and can be ignored, so the
/// `(uid, pkg, pid)` it returns go to [`crate::term_watch::TermWatch`], which
/// escalates to SIGKILL and reports a close only once the process is gone.
/// NUL-split `/proc/<pid>/cmdline`. Empty when the process has gone or has no
/// cmdline at all (kernel threads) — both of which must read as "no identity"
/// rather than as an empty-string identity that matches every bare `pkg`.
fn read_cmdline(pid: u32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|c| {
            c.split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Which of `pkgs` (a uid's blocked/scheduled-out identities), if any, a
/// process — by its already-read exe/argv0/cmdline/cgroup at `pid` — is an
/// instance of. Direct match OR a descendant of one: killing
/// `minecraft-launcher` while the Java game it started plays on would be a
/// limit that visibly does nothing. Ancestry is bounded and cycle-safe.
///
/// `lookup` is the ancestor-tree reader (production always
/// `crate::ancestry::read_proc`); injected here so this decision is
/// unit-tested without a live `/proc`, exactly like every other pure helper
/// in this module (`gift_route`, `bucket_view`, …).
#[allow(clippy::too_many_arguments)]
fn find_blocked_hit<'a, F>(
    pkgs: &'a [String],
    pid: u32,
    exe: Option<&str>,
    argv0: Option<&str>,
    cmdline: &[String],
    cmdline_joined: &str,
    cgroup: Option<&str>,
    lookup: F,
) -> Option<&'a str>
where
    F: Fn(u32) -> Option<crate::ancestry::ProcId> + Copy,
{
    pkgs.iter()
        .find(|pkg| {
            crate::app_rules::pkg_matches_process(pkg, exe, argv0, cmdline, cmdline_joined, cgroup)
                || crate::ancestry::matches_with_ancestors(pid, pkg, lookup)
        })
        .map(String::as_str)
}

///
/// # The site-app runtime lockdown
///
/// `site_apps_by_uid` carries each child's active SITE learning apps. For a
/// child that has any, a Chromium-family process is swept unless it is a
/// sanctioned launch of one of them ([`crate::site_app`]). That inverts the
/// usual shape — a default-deny on the runtime with a precisely-defined
/// carve-out, rather than a blocklist with a hole in it.
///
/// The same sanction also exempts a process from an EXPLICIT `appRules` block
/// of the runtime binary, not just from the implied lockdown. A family whose
/// runtime is Chrome and who also block Chrome must not thereby kill their
/// educational windows — that would be the original problem in a new hat.
#[allow(clippy::type_complexity)]
/// When this daemon started, in clock ticks since boot (0 if unreadable,
/// which spares no older window).
fn daemon_start_time() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(|| start_time_of(std::process::id()).unwrap_or(0))
}

/// A process's start time (field 22 of `stat`).
fn start_time_of(pid: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| crate::proc_facts::parse_stat(&s))
        .map(|(_, t)| t)
}

fn terminate_blocked_processes(
    blocked_by_uid: &std::collections::BTreeMap<u32, Vec<String>>,
    site_apps_by_uid: &std::collections::BTreeMap<u32, Vec<charter_proto::LearningApp>>,
) -> Vec<(u32, String, u32)> {
    use std::os::unix::fs::MetadataExt as _;
    let mut acted = Vec::new();
    if blocked_by_uid.is_empty() && site_apps_by_uid.is_empty() {
        return acted;
    }
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return acted,
    };
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let daemon_started = daemon_start_time();
    for entry in entries.flatten() {
        // Only numeric /proc entries are pids.
        let pid: u32 = match entry.file_name().to_str().and_then(|n| n.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        let path = entry.path();
        // The /proc/<pid> directory is owned by the process's REAL uid. Target
        // only a uid we were asked to enforce — never root/other users.
        let uid = match std::fs::metadata(&path) {
            Ok(m) => m.uid(),
            Err(_) => continue,
        };
        let blocked = blocked_by_uid.get(&uid);
        let sites = site_apps_by_uid.get(&uid);
        if blocked.is_none() && sites.is_none() {
            continue;
        }
        // Resolved executable path (root can read any /proc/<pid>/exe).
        // Shared with `focus.rs`/`ancestry::read_proc` via
        // `ancestry::read_exe_link` so all three readers of this link always
        // agree, including its "<path> (deleted)" stripping (see
        // `read_exe_link`'s doc comment for the divergence this closed).
        let exe = crate::ancestry::read_exe_link(pid);
        // The exe FILE's owner uid — root-owned (`0`) is enforcement-grade:
        // a ward cannot replace or rename their way into that identity. This
        // is what `site_app::is_sanctioned` now requires (C2) so a process
        // wearing a Chromium-recognised argv0 while actually running an
        // arbitrary ward-owned binary is never spared by the same predicate
        // that decides whether it counts as free time.
        // D2: from the magic symlink, NOT the rendered path — an
        // unprivileged user namespace can bind-mount a ward binary over a
        // distro path, making the rendered path claim root ownership and
        // buying a forged runtime the site-app sanction below. See
        // `ancestry::exe_owner_uid`.
        let exe_uid = crate::ancestry::exe_owner_uid(pid);
        // The cgroup line carries a flatpak app's systemd scope
        // (`app-flatpak-<id>-<instance>.scope`) — the reliable flatpak identity.
        let cgroup = std::fs::read_to_string(path.join("cgroup")).ok();
        // NUL-split argv. Needed twice over: argv0 is the only place a wrapper
        // that `exec -a`s its real binary (Google Chrome) still carries the
        // identity the guardian ticked, and the full list is what the site-app
        // sanction check reads.
        let cmdline = read_cmdline(pid);
        let argv0 = cmdline.first().map(String::as_str);

        // A sanctioned educational window is spared BOTH the implied lockdown
        // and any explicit rule naming the runtime binary — decided once, up
        // front, so the two paths can never disagree.
        let home = crate::device_limits::home_for_uid(&passwd, uid);
        let home = home.as_deref();
        let sanctioned = sites.is_some_and(|apps| {
            let ev = crate::site_app::RuntimeEvidence {
                exe: exe.as_deref(),
                exe_uid,
                untampered: crate::ancestry::runtime_untampered_if_runtime(pid, &cmdline),
                home,
            };
            // A window from a launcher older than this daemon is spared until
            // it is closed (never free time); one started since is not.
            let spared = |cmdline: &[String],
                          ev: crate::site_app::RuntimeEvidence<'_>,
                          started: Option<u64>| {
                crate::site_app::is_sanctioned(cmdline, ev, apps)
                    || (started.is_some_and(|t| t <= daemon_started)
                        && crate::site_app::legacy_app_id(cmdline, ev, apps).is_some())
            };
            // The browser process itself…
            spared(&cmdline, ev, start_time_of(pid))
                // …or a renderer/GPU child of one. Their argv is Chromium's own
                // business and bears no resemblance to a launch line, so the
                // only way to ask "is this an educational window?" is to ask
                // whether an ancestor is — using THAT ancestor's own exe_uid,
                // never this process's, so a renderer under a forged browser
                // does not inherit a sanction its own parent never earned. Only
                // the runtime's own real binary shares it: anything else the
                // window opens (a link handler's program) is an ordinary app.
                || (crate::site_app::is_real_runtime_binary(exe.as_deref(), exe_uid)
                    && crate::ancestry::has_ancestor_matching(
                        pid,
                        crate::ancestry::read_proc,
                        |id| spared(&id.cmdline, id.evidence_for(home), id.start_time),
                    ))
        });

        // Which blocked identity, if any, this process is an instance of.
        let blocked_hit = blocked.and_then(|pkgs| {
            // Computed once per process (only when there is a blocked list to
            // test at all), not once per pkg in it.
            let cmdline_joined = cmdline.join(" ");
            find_blocked_hit(
                pkgs,
                pid,
                exe.as_deref(),
                argv0,
                &cmdline,
                &cmdline_joined,
                cgroup.as_deref(),
                crate::ancestry::read_proc,
            )
        });

        // One place decides, and it is pure + exhaustively unit-tested
        // (`site_app::sweep_decision`) — this is the call that decides whether
        // a child's homework window survives the tick.
        let verdict = crate::site_app::sweep_decision(
            sanctioned,
            sites.is_some(),
            crate::site_app::is_runtime_process(&cmdline, exe.as_deref()),
            blocked_hit,
        );
        if let Some(reason) = verdict {
            // `pid` was just confirmed owned by this managed child, so we never
            // signal another user's process. Best-effort SIGTERM.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            acted.push((uid, reason, pid));
        }
    }
    acted
}

/// The managed children's home directories — the per-uid half of the app
/// inventory scan (§2.4). Root-owned launcher dirs need no uid at all; a
/// ward's own `~/.local/share/applications` does, and this module has no
/// identity-DB access of its own. Scoped to roster-LOCKABLE uids only: the
/// parent/admin/root account's home is never treated as a ward's install
/// surface.
fn managed_home_dirs(passwd: &str, roster: &ManagedRoster) -> Vec<String> {
    roster
        .uids()
        .into_iter()
        .filter_map(|uid| home_for_uid(passwd, uid))
        .collect()
}

/// 02b-G3: what an unloadable machine key means for this run — the key to use
/// (`None`: there is no usable identity, so nothing that needs one runs) and
/// the message to log once, if any.
///
/// Split out of [`run`] purely so the decision is testable: `run` itself has no
/// harness (it takes over the process), and the property worth pinning is that
/// a key error yields a degraded run rather than an `Err` out of `run`, which
/// `Restart=always` turns into a crash loop with no enforcement at all.
fn machine_key_outcome(
    loaded: charter_sys::SysResult<[u8; 32]>,
) -> (Option<[u8; 32]>, Option<String>) {
    match loaded {
        Ok(secret) => (Some(secret), None),
        Err(e) => (None, Some(e.to_string())),
    }
}

/// Provision identity, (optionally) stand up the guardian broker, and run the
/// per-child enforce loop forever. Returns only on a fatal setup error.
///
/// Runs inside [`crate::watchdog::enforcement_task`], so relay operations
/// awaited by THIS task (the broker poll, STATUS) keep the watchdog fed
/// between operations, while the same operations reached from any other task
/// (a D-Bus ask, the pair listener) do not vouch for a loop that may be stuck.
pub async fn run(config: DaemonConfig) -> Result<(), String> {
    crate::watchdog::enforcement_task(run_enforcement(config)).await
}

async fn run_enforcement(config: DaemonConfig) -> Result<(), String> {
    // 02b-G3: a machine key that will not load is NOT a reason to exit. `run()`
    // used to `?` this straight out of the process, and with `Restart=always`
    // in the unit that is a crash loop in which NOTHING is enforced — a
    // loose-mode or foreign-owned key file (exactly the condition 02b-G3's own
    // check added) would therefore hand the ward an unlimited machine. It takes
    // the same path 01-B4 opened for a transport that will not construct: say
    // so once, at error level, mark the transport unavailable, stand up no
    // broker, and keep enforcing every clause already cached on disk.
    let (secret, key_error) =
        machine_key_outcome(RealMachineSigner::load_or_create_secret(&config.key_path));
    if let Some(e) = &key_error {
        eprintln!(
            "charterd: ERROR — machine key: {e}. No guardian transport, no pairing and no \
             device pairing code this run; cached clauses are STILL enforced from disk. Fix \
             the key file's owner/mode and restart charterd."
        );
    }

    // Surface this device's pairing code (its pubkey) so the parent can enter it
    // in Kintrinsic to address guardian clauses to THIS device. The pubkey is
    // public — write it world-readable and log it for the setup flow to show.
    if let Some(code) = secret
        .as_ref()
        .and_then(crate::device_code::device_pairing_code)
    {
        let _ = std::fs::write("/var/lib/charter/device.pub", format!("{code}\n"));
        eprintln!("charterd: device pairing code (enter in Kintrinsic): {code}");
    }

    let sys = RealSystem::default();

    // Staged bring-up: observe (log only) / freeze-only / enforce (default).
    let mode = EnforceMode::from_env();
    eprintln!("charterd: enforce mode = {mode:?}");

    // Fail-closed start: block the browser until the first good reconcile — but
    // ONLY when a web-content policy actually exists. On an unconfigured host
    // there is nothing to fail-closed for, and force-locking would block the
    // browser with no reconcile to clear it. Web filtering is also a full-enforce
    // concern; observe/freeze-only leave it off.
    let mut web = WebContentEnforcer::new();
    let mut learn_fs = crate::enactors::learning_apps::RealLearnFs;
    // Installed-app inventory for STATUS (guardian picks native learning apps
    // by name) AND for the `apps` clause's allowlist posture, which blocks
    // "every inventory app not ticked". Seeded BEFORE the loop: the periodic
    // refresh runs after the sweep, so starting empty would leave an allowlist
    // inert for the first tick — and an inventory that exists only from tick
    // two is a rule that briefly isn't. Rescanned when the dirs' mtimes move.
    // Also scans the managed users' own dirs (§2.4) — a one-off passwd/group
    // read here (mirrors the self-heal thaw's own read just below) since
    // `home_for_uid` needs the identity DB, and the loop itself hasn't read
    // it yet at this point in startup.
    let seed_passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let seed_group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let seed_homes = managed_home_dirs(
        &seed_passwd,
        &ManagedRoster::from_system(&seed_passwd, &seed_group),
    );
    // C1 (CRITICAL): a ward-writable scan dir is adversarial input — a
    // `mkfifo` there can block a plain read forever. Three layers, and all
    // three are needed:
    //   1. `scan` refuses the adversarial shapes itself (file type + size);
    //   2. it runs on the blocking pool, so unpredictable filesystem I/O
    //      never occupies an async executor worker — and the mtime
    //      FINGERPRINT rides the SAME hop (N6), since it `stat`s the very
    //      same ward-controlled dirs and would otherwise wedge a worker on
    //      its own while the scan it gates sat safely off-executor;
    //   3. the tick refuses to wait for it forever (`INVENTORY_BUDGET`). (2)
    //      alone does NOT contain this: `.await`ing the handle means a hung
    //      path stalls the enforcement loop regardless of which thread the
    //      hang is on.
    // On no answer, start empty and let the periodic refresh fill it in — the
    // daemon comes up and enforces either way.
    let seed = inventory_within(
        INVENTORY_BUDGET,
        tokio::task::spawn_blocking(move || {
            (
                crate::app_inventory::dirs_fingerprint(&seed_homes),
                crate::app_inventory::scan(&seed_homes),
            )
        }),
    )
    .await;
    // C-C: an inventory that never answered is UNKNOWN, not EMPTY. The
    // difference is load-bearing for §2.4's user-installed learning gate: an
    // empty `user_installed` set reads "nothing on this device is
    // user-installed", so a ward who wedges the seed scan (a hung FUSE mount
    // at `~/.local/share/applications` needs no privilege) and then `flatpak
    // install --user`s a governed learning id would get FREE TIME — the exact
    // hole the gate exists to close, persisting across every backed-off
    // retry. While unknown, `focus::classify` is handed `None` and fails the
    // inventory-dependent arm CLOSED to Screen. The refresh below flips this
    // on its first answer (and, having answered, keeps the previous list on
    // any later stall — a stale inventory is still a KNOWN one).
    let mut inventory_known = inventory_answered(&seed);
    // Set when a scan times out: no further attempt until then (see
    // `INVENTORY_RETRY_AFTER_STALL_SECS`).
    let mut inv_retry_after: i64 = 0;
    if seed.is_none() {
        eprintln!(
            "charterd: app inventory did not answer within {}s at startup — \
             carrying on without it; will retry",
            INVENTORY_BUDGET.as_secs()
        );
        // A timed-out seed's spawn_blocking thread is parked for good
        // (uncancellable) — the first refresh tick must NOT immediately burn
        // a second blocking-pool thread on the same hung path. Same backoff
        // as a timed-out refresh.
        inv_retry_after = sys.clock().now_utc() as i64 + INVENTORY_RETRY_AFTER_STALL_SECS;
    }
    let (mut inv_fingerprint, mut inventory): (u64, Vec<charter_proto::status::AppRef>) =
        seed.unwrap_or_default();
    if matches!(mode, EnforceMode::Enforce) && WebContentEnforcer::is_configured(&sys) {
        let _ = web.force_lock(&sys).await;
    }

    // Independent per-child screen-time enforcement (device-only, multi-child).
    let mut multi = MultiChildEnforcer::new();
    // R3-H1: how long each child's usage-ledger saves have been failing,
    // timed on the monotonic clock from here (the ward can move the wall
    // clock). See `usage_save_guard`.
    let mut usage_saves = crate::usage_save_guard::UsageSaveGuard::new();
    let mono_origin = std::time::Instant::now();
    // R4-1: whether step 4 has saved the ledgers yet this run — the first
    // iteration to reach it saves regardless of cadence.
    let mut ledgers_saved_this_run = false;
    let mut lock = LockState::default();
    let mut term_watch = crate::term_watch::TermWatch::default();
    let lock_bin =
        std::env::var("CHARTER_LOCK_BIN").unwrap_or_else(|_| "/usr/bin/charter-lock".into());

    // Shared queue: the broker's time.extend enactor deposits approved extensions
    // here and the enforce loop drains them into the brokered child's LIVE ledger.
    let extension_inbox: ExtensionInbox = Arc::new(Mutex::new(Vec::new()));
    // Per-child time-left, republished every tick from the LIVE MultiChildEnforcer
    // so `charter status` shows each child their real remaining time (not the
    // stale/empty single-child EnforcerRuntime).
    let time_left_snapshots: TimeLeftSnapshots =
        Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    // The brokered child's subject (the pairing's sole subject) — maps an approved
    // extension to the local uid the loop applies it to.
    let pairing_opt = load_pairing(&sys);
    let brokered_subject_hex: Option<String> =
        pairing_opt.as_ref().map(|p| p.subject_pubkey.to_hex());

    // B4: a corrupted/zero-filled machine secret must not abort the process —
    // it must leave the daemon enforcing whatever clauses are already cached
    // on disk, with the failure reported rather than hidden. Either
    // construction below can fail independently (each is its own transport),
    // and either failing sets this — see `transport_unavailable` on
    // `PublishedState`/`StatusPayload`.
    //
    // G3 folds the machine key itself into the same flag: with no usable key
    // there is no identity to sign or encrypt with, so every transport below is
    // unavailable before it is even attempted, and the guardian is told so
    // through the one field that already means exactly this.
    let mut transport_unavailable = secret.is_none();

    // A dedicated transport handle for the STATUS feed (paired only) — a second
    // stateless relay handle, so publishing status never contends with the
    // broker's own transport. `status_last` throttles per-child re-publishes.
    //
    // Local link (v1): both this facade and the broker's carry the link's
    // outbox, bound below once the link exists over the broker, so every
    // machine→guardian wrap (STATUS here; REQUEST and AUDIT through the
    // broker) is offered locally before its relay publish starts. The release
    // signal is shared by the relay poll task and the link's ingest.
    let link_sink = crate::local_link::LateSink::new();
    let link_control = crate::local_link::LinkControl::new();
    let link_guardian: Option<PubKey> = pairing_opt.as_ref().map(|p| p.guardian_pubkey);
    let (status_tx, status_machine): (Option<Arc<RealTransportFacade>>, Option<PubKey>) =
        match (pairing_opt.as_ref(), secret) {
            (Some(p), Some(secret)) => {
                match RealTransportFacade::try_new(secret, p.guardian_pubkey, p.relays.clone()) {
                    Ok(tx) => {
                        let m = tx.machine;
                        (
                            Some(Arc::new(tx.with_local_sink(link_sink.as_sink()))),
                            Some(m),
                        )
                    }
                    Err(e) => {
                        eprintln!(
                        "charterd: transport unavailable ({e}) — STATUS publish disabled this run"
                    );
                        transport_unavailable = true;
                        (None, None)
                    }
                }
            }
            // Unpaired, or paired with no usable machine key (G3 — already
            // logged at error level above).
            _ => (None, None),
        };
    let mut status_last: std::collections::HashMap<u32, charter_proto::StatusPayload> =
        std::collections::HashMap::new();
    // `clockSteppedBackFrom` stamps that reached no relay, per child, carried
    // until one lands (see `status_emit::clock_stepped_back_from`). Memory
    // only, like `status_last`: after a restart nothing is carried. The
    // marker now only drives the guardian's "clock went backwards" notice;
    // ordering is the durable `seq` below, which a restart does not lose.
    let mut status_step_undelivered: std::collections::HashMap<u32, u64> =
        std::collections::HashMap::new();
    // The device's STATUS `seq` (R2-2/R2-3): strictly increasing across every
    // child and every restart, stored under /var/lib before each publish, so
    // the guardian can order this device's statuses without trusting its
    // wall clock.
    let mut status_seq = crate::status_seq::resume(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    );

    // Offline guardian unlock: derive the guardian↔machine NIP-44 conversation
    // key ONCE (paired only). The lock spawn uses it to compute the expected
    // 8-digit code for a fresh per-lock challenge, so a locked-out ward can be
    // freed by the guardian answering from Kintrinsic — no network, clock, or
    // memorized secret. `None` (unpaired, or a key that won't derive) leaves the
    // lock's device-only escape untouched.
    //
    // Held in `Zeroizing` so it is wiped when the daemon drops it: this key is
    // the guardian↔machine shared secret, and a plaintext copy of it left in
    // freed heap is a copy of the thing every offline unlock is answered
    // against.
    let unlock_conv_key: Option<zeroize::Zeroizing<[u8; 32]>> = pairing_opt
        .as_ref()
        .zip(secret.as_ref())
        .and_then(|(p, s)| {
            charter_transport::nip44::conversation_key_zeroizing(s, p.guardian_pubkey.as_bytes())
                .ok()
        });

    // If paired, stand up the broker for guardian grants (install/exec) + its
    // signal channel. Per-child screen-time enforcement runs either way — a
    // broker of `None` below (unpaired, OR paired but this transport failed
    // to construct, B4) still leaves every cached clause on disk enforced by
    // the rest of this loop, which reads them straight from `sys`, not
    // through the broker.
    // The last good relay poll, kept across restarts (see `LastPollFile`).
    let mut last_poll = crate::local_link::LastPollFile::new(&link_state_dir(&config.key_path));
    let mut poll_window_log = crate::local_link::PollWindowLog::default();
    let (broker, signal_rx): (Option<Arc<RealBroker>>, Option<_>) = match (pairing_opt, secret) {
        // G3: paired, but no usable machine key. There is nothing to sign with,
        // so there is no broker and no pair listener — and, exactly as in the
        // B4 branch below, every clause already cached on disk goes on being
        // enforced by the rest of this loop. The error was logged once at the
        // top of `run`; repeating it here every restart would bury it.
        (Some(_), None) | (None, None) => (None, None),
        (Some(pairing), Some(secret)) => {
            let enforcer = Arc::new(Mutex::new(EnforcerRuntime::new(&sys, "UTC")));
            match RealTransportFacade::try_new(
                secret,
                pairing.guardian_pubkey,
                pairing.relays.clone(),
            ) {
                Ok(transport) => {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    let events: Box<dyn EventSink> = Box::new(ChannelEventSink::new(tx));
                    let broker = Arc::new(build_broker(
                        RealSystem::default(),
                        transport.with_local_sink(link_sink.as_sink()),
                        enforcer.clone(),
                        events,
                        pairing.subject_pubkey,
                        extension_inbox.clone(),
                    ));
                    if let Some(at) = last_poll.load() {
                        broker.restore_last_ok_poll(at);
                    }
                    eprintln!("charterd: paired — guardian grants + per-child limits enforced");
                    (Some(broker), Some(rx))
                }
                Err(e) => {
                    eprintln!(
                        "charterd: transport unavailable ({e}) — no broker this run; \
                         cached clauses are still enforced from disk"
                    );
                    transport_unavailable = true;
                    (None, None)
                }
            }
        }
        (None, Some(secret)) => {
            eprintln!(
                "charterd: not paired — per-child device-only enforcement (limits in {})",
                config.child_limits_dir
            );
            spawn_pair_listener(secret, config.child_limits_dir.clone());
            (None, None)
        }
    };

    // Local link (v1): spawned over the broker in the one arm that has one
    // (paired, keyed, transport up). Built once per run, like every transport
    // above: a pairing, guardian or machine-key change always comes back
    // through a daemon restart (scan-to-pair, RELEASE, a re-pair), which
    // rebuilds it. Held for the daemon's lifetime — dropping the `WardLink`
    // shuts it down. Detached: the loop never awaits it.
    let ward_link: Option<Arc<charter_link::WardLink>> = match (&broker, link_guardian, secret) {
        (Some(b), Some(guardian), Some(secret)) => {
            let ingest = crate::local_link::BrokerIngest::new(b.clone(), link_control.clone());
            match charter_link::WardLink::spawn(
                charter_link::WardLinkConfig {
                    machine_sk: zeroize::Zeroizing::new(secret),
                    guardian,
                    state_dir: link_state_dir(&config.key_path),
                    // The carrier is the guardian's phone, never this
                    // machine: a loopback "guardian" is a local process.
                    allow_loopback: false,
                    prepare_socket: None,
                },
                ingest,
                &tokio::runtime::Handle::current(),
            ) {
                Ok(link) => {
                    link_sink.bind(link.sink());
                    crate::local_link::avahi::spawn(link.clone());
                    eprintln!(
                        "charterd: local link on — looking for the guardian's phone on the \
                         home network (outbound only)"
                    );
                    Some(link)
                }
                Err(e) => {
                    eprintln!("charterd: local link unavailable ({e}) — relays only this run");
                    None
                }
            }
        }
        _ => None,
    };

    // D2: watch the release relays for a newer deb (signed by the pinned
    // release key) and stage it hash-verified under /var/lib/charter/updates.
    // Both modes — an unpaired device-only laptop deserves update news too.
    crate::release_check::real::spawn_release_check();
    // From 0.7.12: the guardian-triggered install of a verified release. Its
    // own task; the tick only hands it the stored `update` clause and reads
    // back the STATUS health line.
    let updater = crate::self_update::real::spawn_updater();

    // Serve the org.forgesworn.Charter1 surface in BOTH modes: `charter time-left`
    // / `charter status` must work for a device-only child too (the guardian-
    // brokered methods return a friendly "not paired yet" until a phone is added).
    //
    // The connection MUST be held for the daemon's lifetime. Dropping the last
    // handle tears the connection down and releases the bus name — which is
    // exactly what happened on every device-only box: the paired path parked a
    // clone inside signal_pump, but the device-only arm dropped `conn` at the
    // end of the match, so one line after "serving …" the name was gone and
    // every user surface (CLI, tray, the lock's ask) read "daemon unavailable"
    // while enforcement ran on, headless and silent.
    let _dbus_conn = match serve(
        broker.clone(),
        time_left_snapshots.clone(),
        brokered_subject_hex.clone(),
        config.child_limits_dir.clone(),
    )
    .await
    {
        Ok(conn) => {
            // The signal pump only exists when a broker emits request updates.
            if let (Some(b), Some(rx)) = (broker.clone(), signal_rx) {
                tokio::spawn(signal_pump(conn.clone(), b, rx));
            }
            eprintln!("charterd: serving org.forgesworn.Charter1 on the system bus");
            Some(conn)
        }
        Err(e) => {
            eprintln!("charterd: D-Bus serve unavailable ({e}); enforcing headless");
            None
        }
    };

    // Fail-safe self-heal: thaw anything a previous (crashed) run left frozen +
    // re-enable VT switching BEFORE re-enforcing, so a crash-restart never strands
    // the box locked. (Restart=on-failure in the unit makes this the recovery path.)
    {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
        let roster = ManagedRoster::from_system(&passwd, &group);
        thaw_all(&sys, &roster, &mut lock).await;
    }

    // Children that have limits but aren't enrolled in charter-managed — warned
    // once each so a mis-enrolled child's un-enforced state is observable, not
    // silent (without per-tick log spam).
    let mut warned_unmanaged: std::collections::HashSet<u32> = std::collections::HashSet::new();

    let interval = Duration::from_secs(config.poll_interval_secs.max(1));
    // Enforcement (session detection, freeze/lock reconcile — all local, cheap)
    // runs on a FAST tick so a freshly-logged-in locked child gets the panel in
    // ~2s, not up to a full poll interval of usable desktop. Network/disk work
    // (relay poll, STATUS publish, web reconcile, usage persist) stays on the
    // configured slow cadence: every `slow_every`-th iteration.
    let fast = Duration::from_secs(2).min(interval);
    let slow_every = (interval.as_secs() / fast.as_secs()).max(1);
    let mut iter: u64 = 0;
    // Charge the active child by the MEASURED awake time between ticks, not
    // a fixed `poll_interval_secs` — the latter systematically under-charges by
    // each tick's processing/relay time. Suspend/hibernate must PAUSE the
    // meter exactly (closing the lid is "not using the device"), so the
    // suspended-time delta is subtracted before the clamp.
    let mut charge = AwakeCharge::new(config.poll_interval_secs);
    // Whether the named model's last tick could read the display at all. Loop
    // state, not configuration: it exists only so the transition is logged
    // ONCE in each direction. An unreadable display charges the screen
    // baseline every two seconds, and a line per tick would bury the one line
    // that says when it started.
    let mut display_unreadable = false;
    // §Times: the times layer's own 10-/1-minute warning edges, per child
    // (the core's count down to Free's WINDOW end, which inside a carved span
    // is not when the ward's time ends — see `times_routing`).
    let mut times_warn: std::collections::BTreeMap<u32, crate::times_routing::WarnTracker> =
        std::collections::BTreeMap::new();
    // §Times: the id of the everything-except time whose site departures the
    // machine-wide web policy currently carries (`None` = Free time's own
    // policy). A change re-renders it on the very next fast tick, rather than
    // waiting up to a minute for the slow-tick reconcile.
    let mut web_time_applied: Option<String> = None;
    // §Times: the last time each child was seen in, so a TRANSITION is logged
    // once rather than every tick.
    let mut times_last: std::collections::BTreeMap<u32, String> = std::collections::BTreeMap::new();
    // G1: the last probed session activity, so a lock/unlock (or idle/active)
    // transition is logged once in each direction rather than every tick —
    // same reasoning as `display_unreadable` above.
    let mut last_activity = charter_schedule::Activity::Active;
    // G1 (DPMS toggle): the per-tick history the Idle decision is folded over.
    // One instantaneous DPMS sample per tick was gameable by a 50 ms
    // off/on loop — see `focus::ActivityHistory`, which holds the rule.
    let mut activity_history = crate::focus::ActivityHistory::default();
    // 04-G6: was this machine running WITHOUT a warden before now? The stamp
    // below is written once a minute; a hole in it bigger than a restart is the
    // cheap half of tamper-evidence — a live USB, a GRUB `init=/bin/bash`, an
    // afternoon of crash-looping and an afternoon switched off all leave the
    // same hole, and the honest reading is "nothing was enforced for N
    // seconds", not an accusation. Computed ONCE, at startup, and carried on
    // the state files and STATUS only until the first STATUS that a relay
    // accepted (L2): an overnight power-off is a gap too, and a figure that
    // rode on every STATUS for the rest of the run read as a daily alarm.
    let mut enforcement_gap_secs = crate::watchdog::gap_secs(sys.clock().now_utc() as i64);
    if let Some(gap) = enforcement_gap_secs {
        eprintln!(
            "charterd: no warden was running on this machine for {gap}s before this start              — nothing was enforced during that time (reported to the guardian)"
        );
    }
    // Relay health wiring (02b-G1/02b-B5 follow-through): consecutive SLOW
    // ticks whose broker poll reported every relay unreachable. Reset to 0 by
    // any tick that reaches a relay at all, so a climbing count means the
    // relay set itself has gone bad, not one bad poll.
    let mut consecutive_unreachable: u32 = 0;
    // Why the app lock last read as not armed (None = armed or simply off),
    // so the reason is logged once per change rather than every tick.
    let mut app_lock_last_reason: Option<String> = None;
    // L5: the last-enforced stamp, written at most once a minute off the async
    // worker (two fsyncs and a directory scan per write).
    let mut stamp = crate::watchdog::Stamp::default();
    // The guardian relay poll runs on its own task (one round at a time,
    // every `interval`), not inline in this loop: a relay round can take
    // minutes against dead relays, and the fast tick must keep re-reading
    // the store so a change that arrived over the local link takes effect
    // within one tick. See `local_link::BrokerPoller` for why this cannot
    // fail open. Finished rounds are drained at the top of every iteration.
    let mut poller: Option<crate::local_link::BrokerPoller> = broker
        .as_ref()
        .map(|b| crate::local_link::BrokerPoller::spawn(b.clone(), link_control.clone(), interval));
    // Whether the in-flight poll's overrun has been reported (once per overrun).
    let mut poll_overdue_logged = false;
    // STATUS publishes run off the loop too (same reason): at most one batch
    // in flight; its per-child outcomes are applied when it has finished.
    let mut status_inflight: Option<(
        std::time::Instant,
        tokio::task::JoinHandle<Vec<StatusOutcome>>,
    )> = None;
    let mut status_overdue_logged = false;
    // The suspended-time counter at the previous iteration: a jump means the
    // machine slept, so the local link retries at once on the new network.
    let mut last_suspended = sys.clock().suspended_secs();
    // The wall clock against CLOCK_BOOTTIME, for spotting a stepped clock.
    let mut clock_guard = crate::clock_anchor::ClockGuard::load(crate::clock_anchor::ANCHOR_PATH);
    reassert_approved_store().await;
    // Tell systemd we are up before the first tick, so `WatchdogSec` starts
    // counting from a daemon that is actually looping.
    crate::watchdog::ping();
    loop {
        let slow_tick = iter.is_multiple_of(slow_every);
        iter = iter.wrapping_add(1);
        let now = sys.clock().now_utc() as i64;
        // Awake seconds since the previous loop iteration (saturating, clamped).
        // Computed every iteration (incl. skips below) so a paused stretch never
        // accumulates into the next real tick's charge.
        let suspended_now = sys.clock().suspended_secs();
        let elapsed = charge.observe(now, suspended_now as i64);
        if crate::local_link::resumed_from_suspend(last_suspended, suspended_now) {
            if let Some(link) = &ward_link {
                link.kick();
            }
        }
        last_suspended = suspended_now;

        // Relay poll rounds finished since the last iteration. The relay-
        // health counter (02b-G1/02b-B5) counts poll ROUNDS that reached no
        // relay, as it always has; it is just read here now.
        if let Some(p) = poller.as_mut() {
            for round in p.drain() {
                consecutive_unreachable = if round.relays_unreachable {
                    consecutive_unreachable.saturating_add(1)
                } else {
                    0
                };
                if let Some(line) = poll_window_log.observe(&round) {
                    eprintln!("{line}");
                }
            }
            if let Some(b) = broker.as_ref() {
                last_poll.keep(b.poll_stamp());
            }
        }
        // A guardian RELEASE authenticated on either route — the relay poll
        // or the local link (S7). Checked every fast tick, so it is acted on
        // within one tick whichever way it came.
        if link_control.released() {
            let n = crate::enactors::exec_allow::withdraw_all(
                &RealApprovedExecStore::default(),
                &RealTrustDb,
            )
            .await;
            if n > 0 {
                eprintln!("charterd: withdrew {n} approved program(s) on release");
            }
            last_poll.forget();
            restart_after_release(poller.as_ref(), ward_link.as_deref());
            return Ok(());
        }
        // M1: a poll task that died (a panicking enactor, a poisoned lock)
        // is respawned; one that keeps dying ends the daemon non-zero, so
        // systemd restarts it — the recovery a panic inline in the loop used
        // to get. Enforcement below runs on cached clauses either way.
        if let Some(p) = poller.as_mut() {
            match p.check(std::time::Instant::now()).await {
                crate::local_link::PollerCheck::Running => {}
                crate::local_link::PollerCheck::Respawned(why) => {
                    poll_overdue_logged = false;
                    eprintln!(
                        "charterd: ERROR — the guardian relay poll task stopped ({why}); \
                         restarted it. Enforcement carried on from cached clauses"
                    );
                }
                crate::local_link::PollerCheck::GaveUp(why) => {
                    if let Some(l) = ward_link.as_deref() {
                        l.shutdown();
                    }
                    return Err(format!(
                        "the guardian relay poll task stopped again ({why}) after {} restarts \
                         in {} minutes",
                        crate::local_link::POLL_MAX_RESPAWNS,
                        crate::local_link::POLL_RESPAWN_WINDOW.as_secs() / 60
                    ));
                }
            }
        }
        // N1: the usage ledgers may drop a far-future day key back only while
        // the kernel reports the clock NTP-synchronised. Read every tick: a
        // read-only `adjtimex` is one cheap syscall. Synchronised is not
        // proof, though (a ward's own NTP server can step it): a forward step
        // within a boot beyond a few minutes keeps it untrusted, across a
        // reboot, until the clock comes back or a day of synchronised running.
        let synced = sys.clock().wall_clock_synchronised();
        let (clock_stepped, clock_line) = clock_guard.observe(now, synced);
        if let Some(line) = clock_line {
            eprintln!("{line}");
        }
        multi.set_clock_trusted(synced && !clock_stepped);
        multi.set_keep_pre_roll(clock_guard.step_open());

        // Who may be frozen/locked this tick: charter-managed CHILDREN only —
        // never the parent/admin/root/system (the lock-out-recovery guarantee).
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
        // FAIL-CLOSED on an unreadable identity DB: an empty passwd/group would
        // collapse the roster to "nobody is managed", which would dismiss an
        // active lock + re-enable VT switching (a fail-OPEN). Instead, preserve
        // the prior enforcement state and retry next tick. (`/etc/passwd` and
        // `/etc/group` are world-readable + rename-atomic, so empty == a transient
        // read failure, never a real state.)
        if passwd.trim().is_empty() || group.trim().is_empty() {
            eprintln!(
                "charterd: /etc/passwd or /etc/group unreadable this tick — \
                 preserving enforcement state"
            );
            // Alive and looping, so the watchdog must not kill us over a
            // transient identity-DB read — but NOT `record`ed: enforcement did
            // not actually run this tick, and the stamp means what it says.
            crate::watchdog::ping();
            tokio::time::sleep(fast).await;
            continue;
        }
        let roster = ManagedRoster::from_system(&passwd, &group);

        // Recovery pause: an admin paused enforcement -> thaw + go idle (the loop
        // stays alive, so removing the flag resumes; the broker keeps polling on
        // the slow cadence).
        if enforcement_paused() {
            thaw_all(&sys, &roster, &mut lock).await;
            // 03-G5: a pause used to `continue` past the state-file publish, so
            // the ward's console and the guardian's view simply stopped moving
            // — indistinguishable from a daemon that had died, and the two want
            // opposite reactions. Keep publishing, and say plainly that this is
            // a pause.
            for user in crate::state_file::published_users() {
                crate::state_file::mark_paused(&user, now, enforcement_gap_secs);
            }
            // …and the same on the GUARDIAN's wire, which is where 03-G5's
            // point actually lands: the phone is the only place a parent looks.
            // The tick below that builds a fresh STATUS is skipped during a
            // pause (every number it reads comes from an enforcement pass that
            // is not running), so re-publish the LAST payload with its numbers
            // frozen, `pausedByAdmin` set and nothing locked — which is the
            // truth, `thaw_all` having just run. `should_emit_status` gives it
            // the ordinary cadence: once when the pause starts (nothing is
            // locked any more — a displayable state change) and then on the
            // heartbeat, so a pause is neither a flood nor a silence.
            //
            // A device paused since before charterd started has no last
            // payload to freeze and so publishes nothing: there are no numbers
            // to report and inventing some would be worse than the state file's
            // own account, which is published above regardless.
            if let Some(stx) = &status_tx {
                let mut gap_delivered = false;
                for (uid, last) in status_last.iter_mut() {
                    let mut cur = paused_status(last, now as u64);
                    // A gap already delivered is not re-sent on the frozen copy.
                    if enforcement_gap_secs.is_none() {
                        cur.enforcement_gap_secs = None;
                    }
                    // Re-stamped, never copied from the frozen payload.
                    cur.clock_stepped_back_from = crate::status_emit::clock_stepped_back_from(
                        Some(last),
                        cur.ts,
                        status_step_undelivered.get(uid).copied(),
                    );
                    if crate::status_emit::should_emit_status(
                        Some(last),
                        &cur,
                        STATUS_HEARTBEAT_SECS,
                    ) {
                        // Re-stamped, never copied: the frozen payload's seq
                        // is the one already published.
                        cur.seq = Some(crate::status_seq::next_durable(&mut status_seq));
                        let delivered = stx.emit_status(&cur.to_json(), now as u64).await;
                        if delivered && cur.enforcement_gap_secs.is_some() {
                            gap_delivered = true;
                        }
                        match (delivered, cur.clock_stepped_back_from) {
                            (false, Some(from)) => {
                                status_step_undelivered.insert(*uid, from);
                            }
                            (true, _) => {
                                status_step_undelivered.remove(uid);
                            }
                            (false, None) => {}
                        }
                        // One relay round trip PER CHILD, awaited, with the
                        // watchdog's clock running: a family of four on a relay
                        // that has gone quiet spends four timeouts inside one
                        // pass of this loop, and a paused daemon killed by the
                        // watchdog is thawed by `ExecStopPost` exactly like a
                        // running one (04-G5). The main path pings after every
                        // emit for this reason; the paused path must too.
                        crate::watchdog::ping();
                        *last = cur;
                    }
                }
                if gap_delivered {
                    enforcement_gap_secs = None;
                }
            }
            // The tick is alive and doing its job — a pause is not a hang, and
            // the watchdog must not kill a deliberately idle daemon.
            crate::watchdog::ping();
            stamp.record(now);
            // The broker keeps polling during a pause: on its own task now
            // (`poller`), so there is nothing to await here.
            tokio::time::sleep(fast).await;
            continue;
        }

        // 1) Load each child's config and resolve their EFFECTIVE policy
        //    (Signet-first): a paired guardian's per-child clauses (cached in the
        //    ChildClauseStore by the broker — its relay poll task or a local-
        //    link ingest — shared on-disk with this `sys`, and re-read here
        //    every fast tick) are authoritative; the local device-only limits are the
        //    fallback for a child the guardian hasn't set. Filtered to lockable
        //    children so a stray limits.d file can never enroll an admin/root.
        let mut configs = load_child_configs(&config.child_limits_dir);
        // 02b-G8: a guardian subject claimed by two children is REPORTED here
        // (once per change of the claimant set, not per tick) and otherwise
        // left bound, so the guardian's clauses stay enforced on every
        // claimant — dropping it left a child with no device-only limits
        // unconstrained (see `child_policy::drop_duplicate_subjects`).
        crate::child_policy::drop_duplicate_subjects(&mut configs);
        let configs = configs;
        // The stored `update` clause (one per paired ward; the machine is
        // updated once), handed to the updater on the slow cadence. The
        // updater decides; nothing here installs.
        if slow_tick {
            updater.set_clause(crate::self_update::pick_clause(configs.iter().filter_map(
                |(_, cfg)| {
                    sys.child_clauses()
                        .get_child_clause(cfg.subject.as_deref()?, ClauseKind::Update.store_key())
                        .ok()
                        .flatten()
                },
            )));
        }
        let policies: Vec<_> = resolve_child_policies(&sys, &passwd, &configs)
            .into_iter()
            .filter(|(uid, _)| {
                let lockable = roster.is_lockable(*uid);
                // Observability: a child with limits who isn't a charter-managed
                // member is NOT enforced (the daemon has no authority to freeze a
                // non-managed uid). Warn once so this isn't a silent fail-open.
                if !lockable && warned_unmanaged.insert(*uid) {
                    eprintln!(
                        "charterd: uid {uid} has limits but isn't in the charter-managed \
                         group — NOT enforced (re-run Kintrinsic Setup for them)"
                    );
                }
                lockable
            })
            .collect();
        multi.sync(&policies, now, load_child_ledgers);
        // Re-assert every tick: `sync` rebuilds a child who dropped out of
        // `configs` for a tick, and a rebuilt child must not come back with
        // its budget released while its saves are still failing.
        {
            let uids = multi.uids();
            usage_saves.retain(&uids);
            for uid in uids {
                multi.set_usage_unsaved(uid, usage_saves.is_unsaved(uid));
            }
        }

        // 1a) Every managed child's app buckets ("Play is an hour a day"),
        //     read once from their `buckets` clause and shared by every
        //     consumer this tick: the week-roll policy just below, the
        //     gift/time.extend group routing (1c/1b), the foreground meter
        //     (2), the ward's own view (2b), and the spent-bucket sweep
        //     (2c). Read once because independent re-reads could straddle a
        //     clause arriving mid-tick and disagree with each other on the
        //     same screen. Fail-safe: no/garbage clause → no buckets, so an
        //     unreadable cap confiscates nothing.
        let buckets_by_uid: std::collections::BTreeMap<u32, charter_schedule::GrantBuckets> =
            configs
                .iter()
                .filter_map(|(user, cfg)| {
                    let subject = cfg.subject.as_deref()?;
                    let uid = uid_for_user(&passwd, user)?;
                    if !roster.is_lockable(uid) {
                        return None;
                    }
                    let json = sys
                        .child_clauses()
                        .get_child_clause(subject, ClauseKind::Buckets.store_key())
                        .ok()
                        .flatten()?;
                    Some((uid, parse_buckets(Some(&json))?))
                })
                .collect();
        // The buckets clause's own tz/weekStart is the week-roll authority
        // for a buckets-only family (no budget clause in force) — see the
        // precedence comment in `MultiChildEnforcer::tick_attributed`.
        // Refreshed for EVERY tracked child each tick, not just those with a
        // live clause right now, so a removed/expired buckets clause falls
        // back to the enforcement tz rather than sticking to a stale one.
        for (uid, _) in &policies {
            match buckets_by_uid.get(uid) {
                Some(body) => multi.set_buckets_policy(*uid, Some(&body.tz), body.week_start),
                None => multi.set_buckets_policy(*uid, None, None),
            }
        }

        // 1a-bis-times) Every managed child's `times` clause (§Times, store key
        //     17), read once and shared by everything below that needs to know
        //     which time a child is in. Fail-safe in the restrictive direction:
        //     absent/garbage/`v` too high ⇒ `None`, and every TAGGED window then
        //     locks (`times_routing`). A child with no guardian binding has no
        //     times clause.
        let times_by_uid: std::collections::BTreeMap<u32, charter_spine::times::GrantTimes> =
            configs
                .iter()
                .filter_map(|(user, cfg)| {
                    let subject = cfg.subject.as_deref()?;
                    let uid = uid_for_user(&passwd, user)?;
                    if !roster.is_lockable(uid) {
                        return None;
                    }
                    let json = sys
                        .child_clauses()
                        .get_child_clause(subject, ClauseKind::Times.store_key())
                        .ok()
                        .flatten();
                    Some((uid, crate::times_routing::parse_times(json.as_deref())?))
                })
                .collect();

        // 1a-ter) Every managed child's `askFirst` apps ("ask before opening
        //     Minecraft"), resolved to labels via the installed-app inventory
        //     right here — so the tray/console can render "Ask to open" rows
        //     with no policy read of their own (state_file's DTO just carries
        //     the answer). Fail-safe like every other apps-clause read: no/
        //     garbage/paused clause, or an empty hint, yields nothing.
        let ask_first_by_uid: std::collections::BTreeMap<
            u32,
            Vec<charter_ipc::dto::AskFirstAppView>,
        > = configs
            .iter()
            .filter_map(|(user, cfg)| {
                let subject = cfg.subject.as_deref()?;
                let uid = uid_for_user(&passwd, user)?;
                if !roster.is_lockable(uid) {
                    return None;
                }
                let json = sys
                    .child_clauses()
                    .get_child_clause(subject, ClauseKind::Apps.store_key())
                    .ok()
                    .flatten()?;
                let apps =
                    crate::apps_policy::ask_first_apps_from_apps(Some(&json), &inventory, now);
                (!apps.is_empty()).then_some((uid, apps))
            })
            .collect();

        // 1a-bis) Refresh each guardian-bound child's cross-device usage view
        //     (USAGE_SYNC, B3) from the broker-verified store, so the budget
        //     dimension enforces the POOLED spend (union rule when both minute
        //     journals exist). Absent/stale views degrade to local-only.
        let mut stand_downs: std::collections::BTreeMap<u32, i64> =
            std::collections::BTreeMap::new();
        for (user, cfg) in &configs {
            let (Some(subject), Some(uid)) = (cfg.subject.as_deref(), uid_for_user(&passwd, user))
            else {
                continue;
            };
            multi.set_consolidated(uid, crate::usage_pool::load_consolidated(&sys, subject));
            // A guardian stand-down ("finish up now") for this child, refreshed
            // from the same verified store. Level-triggered like the pooled view:
            // None once it is lifted or lapses, so the ward comes straight back.
            let stand_down = charter_spine::standdown::stand_down_now(
                &charter_spine::standdown::ChildSlot {
                    store: sys.child_clauses(),
                    subject_hex: subject,
                },
                now.max(0) as u64,
            );
            // §Times: the same countdown caps a running named time's figure.
            if let Some(sd) = stand_down {
                stand_downs.insert(uid, sd.secs_until_lock);
            }
            multi.set_stand_down(uid, stand_down);
        }

        // The ward the pairing is for: the only one whose lock offers an ask.
        let bound_ward_uid = brokered_subject_hex
            .as_deref()
            .and_then(|sh| crate::device_limits::uid_for_subject(&passwd, &configs, sh));

        // 1b) Apply any guardian-approved time.extend grants the broker enacted to
        //     the brokered child's LIVE ledger (so an extension actually extends/
        //     unlocks them, not just the D-Bus readout). Mapped subject -> uid via
        //     the child config that charter-pair bound; only drained once the uid
        //     resolves, so a not-yet-set-up child never loses an extension.
        if let Some(bound_uid) = bound_ward_uid {
            let pending =
                std::mem::take(&mut *extension_inbox.lock().unwrap_or_else(|e| e.into_inner()));
            for p in pending {
                // Credit whoever the request record says asked, not whoever
                // the pairing is for.
                let recorded = broker
                    .as_ref()
                    .and_then(|b| b.status(&p.req_id).into_iter().next())
                    .and_then(|r| r.caller_uid);
                let uid = credit_uid(recorded, |u| roster.is_lockable(u), bound_uid);
                // A per-group grant (`bucket_id` set) credits that bucket's
                // own pool; a TYPED grant (§Times, `time_id` set) credits that
                // named time's own pool — never Free's, which would unlock
                // the device as Free time; the ordinary whole-device routing
                // credits the schedule/budget pool the enactor decided on.
                // Before times this match had no typed arm and a typed grant
                // fell into `(None, None)`: approved, and silently dropped.
                match crate::times_routing::pending_route(&p) {
                    crate::times_routing::PendingRoute::Bucket(bucket_id) => {
                        multi.apply_bucket_extension(uid, p.at, &p.req_id, p.minutes, bucket_id);
                    }
                    crate::times_routing::PendingRoute::Time(time_id) => {
                        let newly =
                            multi.apply_time_extension(uid, p.at, &p.req_id, p.minutes, time_id);
                        // Banked, but enacted only once the device's `times`
                        // clause defines the id (`times_routing::state_for`
                        // offers known pools only): an unknown id gives NO
                        // extra time rather than the wrong kind of it.
                        if newly && !crate::times_routing::is_known(times_by_uid.get(&uid), time_id)
                        {
                            eprintln!(
                                "charterd: a granted time.extend for uid {uid} names time \
                                 {time_id:?}, which this device's times clause does not \
                                 define — no extra time until it does"
                            );
                        }
                    }
                    crate::times_routing::PendingRoute::Dimension(dim) => {
                        multi.apply_extension(uid, p.at, &p.req_id, p.minutes, dim);
                    }
                    crate::times_routing::PendingRoute::Nothing => {}
                }
            }
        }

        // 1c) Minutes the guardian GAVE, with no ask outstanding — the same
        //     ledger a granted ask lands in, so nothing downstream needs a new
        //     case. Every configured child, not just the brokered one: a gift
        //     is addressed to a child, not to whoever last asked. Every live
        //     gift filed for the child is applied, not just the slot's (two in
        //     one poll would otherwise lose the first); each is re-read every
        //     tick until it is retired, the ledger's id keeping it to one
        //     application, and retired only once every ledger holding it is
        //     saved (4).
        let mut applied_gifts: std::collections::BTreeMap<u32, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for (user, cfg) in configs.iter() {
            let (Some(subject), Some(uid)) = (cfg.subject.as_deref(), uid_for_user(&passwd, user))
            else {
                continue;
            };
            let ids = apply_live_gifts(
                &sys,
                &mut multi,
                uid,
                subject,
                now,
                buckets_by_uid.get(&uid),
                times_by_uid.get(&uid),
            );
            applied_gifts
                .entry(uid)
                .or_default()
                .extend(ids.into_iter().map(|id| (subject.to_string(), id)));
        }

        // 1d) Minutes given or TAKEN BACK at this computer, by an admin who
        //     typed their password into the console (see `local_adjust`). Keyed
        //     by uid, not subject, so this is the ONLY give/take path that
        //     works on a standalone box with no guardian phone paired — which
        //     is most of them when someone is simply setting up a family
        //     laptop. Re-read every tick; the ledger's id list keeps each
        //     entry to one application.
        for (uid, _) in &policies {
            let record = crate::local_adjust::AdjustRecord::load(*uid);
            if record.entries.is_empty() {
                continue;
            }
            let net = crate::local_adjust::apply_to(&mut multi, *uid, now, &record);
            if net != 0 {
                eprintln!("charterd: local adjustment — {net:+}m for uid {uid}");
            }
        }

        // 2) Charge the active (foreground) child; judge every child on their own.
        //    The tick is attributed to a bucket by foreground-window identity:
        //    inside a guardian-designated learning app, time is time-free. The
        //    probe only runs for a child with a live learning/buckets/appRules/
        //    apps clause (I5 — empty everywhere short-circuits before any X
        //    traffic; an appRules-only family must still probe, since that's
        //    exactly the family whose renamed-binary bypass §2.3 exists for).
        // Session detection + focus-window attribution shell out to
        // loginctl/charter-xclients and scan /proc — all synchronous, and on a
        // wedged X/logind each blocks up to ~2s. Run them on the blocking pool
        // so a stalled probe can't occupy this worker and starve the D-Bus
        // serve task. Ordering is preserved: uid first, then the X probe, then
        // the focus classification.
        let active = tokio::task::spawn_blocking(active_session_uid)
            .await
            // B6: no answer this tick — nobody is charged, nothing is thawed,
            // and the next tick asks again. A panicking probe must not be a
            // crash-loop that thaws the box on every exit.
            .unwrap_or(None);

        // 2-pre) ONE `charter-xclients` run for the whole tick (G1 + the
        //     one-probe rule in `focus::snapshot_tick`). It answers three
        //     separate questions that used to cost a probe each:
        //       * is this tick screen time at all (DPMS power level);
        //       * which meter/bucket the foreground window is (Session model);
        //       * which named allowances have a window open (Named model).
        //     Skipped entirely when NOTHING is metered on this box, so an
        //     unconfigured host still never pays for an X probe — the I5
        //     inert-until-clause property, now keyed on "is any child governed"
        //     rather than on which clause kinds are live, because the activity
        //     question is asked for every governed child regardless of clause.
        let session_x = if policies.is_empty() {
            None
        } else {
            tokio::task::spawn_blocking(active_session_x)
                .await
                .ok()
                .flatten()
        };
        let xsnap = match session_x {
            Some((display, xauth)) => tokio::task::spawn_blocking(move || {
                crate::focus::snapshot_tick(&display, xauth.as_deref())
            })
            .await
            .ok()
            .flatten(),
            None => None,
        };
        // G1: screen time is time the SCREEN IS ON. logind's `IdleHint`/
        // `LockedHint` used to answer this and are settable by the ward's own
        // session with no polkit prompt — a ward who looped `SetIdleHint true`
        // was never charged. They are not read anywhere in this daemon now.
        // No snapshot (no display, Wayland, a helper that failed, an X server
        // with no DPMS extension) is `Active`: fail toward charging.
        //
        // And it takes MORE than one sample. A single DPMS reading per tick was
        // gameable by a 50 ms `off`/`on` loop that left the screen perfectly
        // usable and half the ticks uncharged; the history below requires the
        // same powered-down level on three consecutive ticks AND an X server
        // that has seen no input for 6 s. A tick with no snapshot feeds it
        // `None`, which resets the streak — exactly as a powered-on tick does.
        let activity = activity_history.observe(
            xsnap.as_ref().and_then(|s| s.dpms_level()),
            xsnap.as_ref().and_then(|s| s.idle_ms()),
        );
        // Log the TRANSITION, not the state — same discipline as the Named
        // model's `display_unreadable` line below: this branch runs every
        // couple of seconds, and the fact worth having in the journal is
        // when the meter stopped charging and when it started again.
        if activity != last_activity {
            if activity != charter_schedule::Activity::Active {
                eprintln!(
                    "charterd: the screen is powered down ({activity:?}) — screen-time charging \
                     is paused until the display comes back on"
                );
            } else {
                eprintln!("charterd: the screen is on again — charging resumed");
            }
            last_activity = activity;
        }
        // A ward we have frozen behind our own lock is not using the
        // machine, whatever the screen says: their time is not charged.
        let activity =
            charge_while_frozen(activity, active.is_some_and(|u| lock.frozen.contains(&u)));
        let learning_apps = active
            .map(|uid| multi.learning_apps(uid))
            .unwrap_or_default();
        // `buckets_by_uid` was already read at 1a (shared with the week-roll
        // policy + gift/time.extend group routing above); this tick's
        // foreground bucket comes from that same map.
        let buckets_body = active
            .and_then(|uid| buckets_by_uid.get(&uid).cloned())
            .unwrap_or_default();
        // §2.3's governed-identity vocabulary needs appRules + the standing
        // `apps` clause too — read fresh here for the active uid only (the
        // SAME two clauses the per-app sweep below reads for every child this
        // tick; this is not a new class of I/O, just an earlier read of it).
        // Fail-safe empty on any parse/read failure, same as every other
        // clause read in this file.
        let active_subject = active.and_then(|uid| {
            configs
                .iter()
                .find(|(u, _)| uid_for_user(&passwd, u) == Some(uid))
                .and_then(|(_, c)| c.subject.clone())
        });
        let app_rule_pkgs: Vec<String> = active_subject
            .as_deref()
            .and_then(|subject| {
                sys.child_clauses()
                    .get_child_clause(subject, ClauseKind::AppRules.store_key())
                    .ok()
                    .flatten()
            })
            .and_then(|json| serde_json::from_str::<charter_schedule::GrantAppRules>(&json).ok())
            .map(|g| g.rules.into_iter().map(|r| r.pkg).collect())
            .unwrap_or_default();
        // A paused `apps` clause governs nothing right now, so its lists must
        // not silently suppress the counter either.
        let apps_clause_pkgs: Vec<String> = active_subject
            .as_deref()
            .and_then(|subject| {
                sys.child_clauses()
                    .get_child_clause(subject, ClauseKind::Apps.store_key())
                    .ok()
                    .flatten()
            })
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|v| charter_proto::GrantApps::from_value(&v).ok())
            .filter(|g| !g.is_paused())
            .map(|g| g.blocked.into_iter().chain(g.allowed).collect())
            .unwrap_or_default();
        // The tick's ONE snapshot (taken at 2-pre) answers ALL THREE questions
        // here — which meter, which bucket, unrecognised — and the activity
        // decision above besides. Two probes could straddle an app switch and
        // credit one app's second to another app's allowance. Classification is
        // skipped entirely when NOTHING governs this child, so a governed box
        // with an ungoverned child still pays only for the probe the activity
        // decision already needed.
        let (bucket, app_bucket, unrecognised) = if learning_apps.is_empty()
            && buckets_body.buckets.is_empty()
            && app_rule_pkgs.is_empty()
            && apps_clause_pkgs.is_empty()
        {
            (charter_schedule::Bucket::Screen, None, false)
        } else {
            match xsnap.clone() {
                Some(snap) => {
                    let b = buckets_body.clone();
                    // C-C: `None` while the inventory has never answered —
                    // `classify` then refuses the free-time grant that
                    // depends on it (unknown ≠ empty; see the seed comment).
                    let user_installed = user_installed_for_classify(inventory_known, &inventory);
                    let governed = crate::focus::governed_pkgs(
                        &learning_apps,
                        &b,
                        &app_rule_pkgs,
                        &apps_clause_pkgs,
                    );
                    // D1: §2.3 no longer needs to know who the ward is. The
                    // ward-authored-payload limb (`java -jar ~/x.jar`) is
                    // deleted — it could not be told apart from a system app
                    // opening the child's own document, and the counter now
                    // scopes itself to ward-owned EXECUTABLES, which
                    // `exe_uid` settles on its own.
                    tokio::task::spawn_blocking(move || {
                        crate::focus::attribute_snapshot(
                            &snap,
                            &learning_apps,
                            &b,
                            user_installed.as_ref(),
                            &governed,
                        )
                    })
                    .await
                    // No attribution this tick: the plain screen baseline, the
                    // same answer an unreadable display already gives.
                    .unwrap_or((
                        charter_schedule::Bucket::Screen,
                        None,
                        false,
                    ))
                }
                None => (charter_schedule::Bucket::Screen, None, false),
            }
        };
        // WHAT the active child's allowance is spent on. Read from the child
        // actually at the machine — the model is a property of one charter, and
        // only the active session accrues.
        let active_model = active
            .and_then(|uid| policies.iter().find(|(u, _)| *u == uid))
            .map(|(_, pol)| charter_schedule::TimeModel::of(pol.budget.as_ref()))
            .unwrap_or(charter_schedule::TimeModel::Session);
        // §Times: WHAT the active child's tick charges depends on which time
        // they are in, read off the state BEFORE this tick (the same one-tick
        // lag every other per-tick input lives with). A named time with
        // `countsAgainstBudget: false` charges as Idle — the core's one lever
        // for "nothing to the budget, nothing to any bucket" — and every other
        // state charges exactly as before (`times_routing::charge_activity`).
        let charge = active
            .and_then(|uid| {
                let pol = policies.iter().find(|(u, _)| *u == uid).map(|(_, p)| p)?;
                crate::times_routing::state_for(
                    &multi,
                    pol.schedule.as_ref(),
                    pol.budget.as_ref(),
                    times_by_uid.get(&uid),
                    inventory_known,
                    stand_downs.get(&uid).copied(),
                    uid,
                    now,
                )
            })
            .map(|st| crate::times_routing::charge_activity(activity, &st.verdict))
            .unwrap_or(activity);
        let mut decisions = match active_model {
            charter_schedule::TimeModel::Session => {
                // Nobody is metering from the display this tick (this child is
                // on the session model, or there is no active child at all), so
                // the Named fallback's remembered state is about a session that
                // is no longer in front. Clear it silently — keeping it would
                // swallow the FIRST line of the next Named child's outage,
                // which is the one line worth having.
                display_unreadable = false;
                multi.tick_attributed_with(
                    charge,
                    active,
                    now,
                    elapsed,
                    bucket,
                    app_bucket.as_deref(),
                    unrecognised,
                )
            }
            // Named: every allowance with a window open, not just the focused
            // one. Read off the SAME snapshot as the focused-window path and
            // the activity decision — the tick's one probe. `None` there covers
            // both "no display to resolve at all" (a Wayland seat, no Xorg on
            // the active VT) and "found it, could not read it": indistinguish-
            // able for metering, and charged the same.
            charter_schedule::TimeModel::Named => {
                let open = {
                    let b = buckets_body.clone();
                    // Named is read off the ACTIVE child's own budget, so
                    // `active` is Some here by construction. `u32::MAX`
                    // owns no process, so even an impossible None can only
                    // lose the unidentified-window fallback, never widen
                    // it to somebody else's processes.
                    let ward_uid = active.unwrap_or(u32::MAX);
                    let snap = xsnap.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::focus::open_bucket_ids_snapshot(snap.as_ref(), &b, ward_uid)
                    })
                    .await
                    // `None` already means "this display could not be
                    // read", which is exactly what a probe that did not
                    // answer amounts to — and it charges the Session
                    // baseline rather than nothing.
                    .unwrap_or(None)
                };
                // Log the TRANSITION, not the state: this branch runs every
                // two seconds, and the fact worth having in the journal is
                // when the meter started falling back and when it stopped.
                if open.is_none() != display_unreadable {
                    display_unreadable = open.is_none();
                    if display_unreadable {
                        eprintln!(
                            "charterd: warning — the active display cannot be read, so the named \
                             time model cannot see what is open. Charging the screen baseline \
                             each tick (named allowances are NOT being spent) until it can."
                        );
                    } else {
                        eprintln!(
                            "charterd: the active display is readable again — named allowances \
                             are being metered normally"
                        );
                    }
                }
                multi.tick_open_with(
                    charge,
                    active,
                    now,
                    elapsed,
                    bucket,
                    open.as_deref(),
                    unrecognised,
                )
            }
        };

        // 2-times) Which TIME each child is in (§Times), folded into the core's
        //     decisions. The core still runs a TAGGED window as Free time (it
        //     is shared with Android and predates tags), so this is where an
        //     unknown tag LOCKS, an only-these time locks on an unknown
        //     inventory, a non-counting named window opens over a spent budget,
        //     and a named pool runs once Free's own pools are dry — see
        //     `times_routing` for each fail direction. The freeze and the lock
        //     screen are level-triggered on `locked`, so the override is all it
        //     takes; transitions between times happen here, on the tick.
        let times_states: std::collections::BTreeMap<u32, crate::times_routing::TimesState> =
            policies
                .iter()
                .filter_map(|(uid, pol)| {
                    Some((
                        *uid,
                        crate::times_routing::state_for(
                            &multi,
                            pol.schedule.as_ref(),
                            pol.budget.as_ref(),
                            times_by_uid.get(uid),
                            inventory_known,
                            stand_downs.get(uid).copied(),
                            *uid,
                            now,
                        )?,
                    ))
                })
                .collect();
        for d in decisions.iter_mut() {
            if let Some(st) = times_states.get(&d.uid) {
                crate::times_routing::apply_to_decision(d, st);
            }
        }
        for (uid, st) in &times_states {
            // A named pool running out of any window burns WALL CLOCK, for
            // every child, active or not — exactly as Free's schedule pool
            // does in the core ("+30 minutes of Learning time" is a span, not
            // a usage meter). Only while it is the thing keeping them open.
            if let Some(id) = crate::times_routing::burning_pool(&st.verdict) {
                multi.burn_time_pool(*uid, now, id, elapsed);
            }
            let now_in = match &st.verdict {
                crate::times_routing::Verdict::Named { id, from_pool, .. } => {
                    format!("{id}{}", if *from_pool { " (given time)" } else { "" })
                }
                crate::times_routing::Verdict::Locked(why) => format!("locked ({why:?})"),
                crate::times_routing::Verdict::Core { .. } if st.remaining.locked => {
                    "locked".to_string()
                }
                crate::times_routing::Verdict::Core { .. } => "free".to_string(),
            };
            // Only for a child the times layer is actually steering, so a
            // family with no named times gets no new journal lines.
            if times_last.get(uid) != Some(&now_in) {
                if st.in_play {
                    eprintln!("charterd: uid {uid} is now in time: {now_in}");
                }
                times_last.insert(*uid, now_in);
            }
        }
        times_last.retain(|uid, _| times_states.contains_key(uid));

        // 2b) Republish each child's time-left so `charter status` (served over
        //     D-Bus, keyed by the calling uid) reflects their REAL remaining time,
        //     AND write it to the world-readable state file the consoles read
        //     (see `state_file`: D-Bus answers for the CALLER, which is no use
        //     to a guardian asking about their child).
        {
            // B6: a poisoned lock is recovered, never re-panicked. A panic
            // anywhere in the tick while this was held used to poison it and
            // take `TimeLeft()` down inside the D-Bus handler too.
            let mut snap = time_left_snapshots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            snap.clear();
            for (uid, pol) in &policies {
                // §Times: the time-folded breakdown, so the ward's readout
                // (and the D-Bus `TimeLeft`) sees a named pool or a times lock.
                let rem = times_states
                    .get(uid)
                    .map(|st| st.remaining)
                    .or_else(|| multi.remaining(*uid, now));
                if let Some(r) = rem {
                    let mut view = remaining_to_view(&r, now);
                    if pol.learning.as_ref().is_some_and(|l| !l.is_paused()) {
                        view.learning_today_seconds = multi.learning_today(*uid, now);
                    }
                    view.used_today_seconds = multi.used_today(*uid, now);
                    // Each named bucket's own day ("Play: 22 of 60 used"), so a
                    // ward can see which allowance is nearly gone instead of
                    // discovering it when an app refuses to open.
                    if let Some(body) = buckets_by_uid.get(uid) {
                        view.buckets = body
                            .buckets
                            .iter()
                            .map(|b| {
                                // Raw meters (what the ward actually spent) —
                                // `used_seconds` always shows the true figure,
                                // paused or not, and `spent` below carries the
                                // SAME raw totals: M-4 (2026-08-03) found that
                                // subtracting the extra from spent instead of
                                // adding it to the cap saturates at zero for as
                                // long as spent < extra, which freezes the
                                // ward's displayed remaining at the base cap
                                // the whole time the surplus is being spent —
                                // "15m of 15m left" hardware-proven unmoving
                                // through 18m24s of play. `bucket_view` now
                                // does the cap-plus-extra math itself.
                                let day_used =
                                    multi.app_bucket_today(*uid, &b.id, now).unwrap_or(0);
                                let week_used =
                                    multi.app_bucket_week(*uid, &b.id, now).unwrap_or(0);
                                // A `time.extend`/gift grant to this bucket
                                // lifts BOTH walls today — the extra is a
                                // single today-only pool shared by the day and
                                // week axes (see `ExtensionLedger::apply_bucket`).
                                let extra = multi.bucket_extra(*uid, &b.id, now).unwrap_or(0);
                                let spent = charter_schedule::BucketSpent {
                                    day_secs: day_used,
                                    week_secs: week_used,
                                };
                                bucket_view(b, body.is_paused(), day_used, spent, extra)
                            })
                            .collect();
                    }
                    // The `askFirst` apps still gated right now, so the same
                    // tray/console reading this view can offer "Ask to open"
                    // without a policy read of their own.
                    if let Some(apps) = ask_first_by_uid.get(uid) {
                        view.ask_first = apps.clone();
                    }
                    // Which time, until when, what follows, what is allowed,
                    // and which kinds of time an ask may name (§Times).
                    // `None` for a child with no named times and no tags.
                    if let Some(st) = times_states.get(uid) {
                        view.time = crate::times_routing::times_view(
                            st,
                            pol.schedule.as_ref(),
                            times_by_uid.get(uid),
                            &inventory,
                            enforcement_tz_of(pol.schedule.as_ref(), pol.budget.as_ref()),
                            now,
                        )
                        .map(Box::new);
                    }

                    if let Some(user) = user_for_uid(&passwd, *uid) {
                        let paired = configs
                            .iter()
                            .any(|(u, c)| u == &user && c.subject.is_some());
                        crate::state_file::publish(&crate::state_file::PublishedState {
                            v: crate::state_file::STATE_VERSION,
                            user,
                            at: now,
                            time_left: view.clone(),
                            local_adjust_minutes: crate::local_adjust::AdjustRecord::load(*uid)
                                .net_minutes_since(now - 24 * 3600),
                            paired,
                            guardian_rules_in_force: pol.source
                                == charter_spine::child_policy::PolicySource::Guardian,
                            paused_by_admin: false,
                            enforcement_gap_secs,
                            transport_unavailable,
                        });
                    }
                    snap.insert(*uid, view);
                }
            }
        }

        // 2c) Per-app rules: the guardian's `appRules` clause (kind 6, routed
        //     per-child into the child clause store just like `learning`) can
        //     block specific apps outright or outside their own allowed hours.
        //     Read each managed child's clause and compute the `pkg`s blocked
        //     NOW (fail-safe: no/garbage clause → empty). Inert when unset — an
        //     empty map short-circuits the /proc sweep below, so an unconfigured
        //     host never pays for it.
        let mut blocked_by_uid: std::collections::BTreeMap<u32, Vec<String>> =
            std::collections::BTreeMap::new();

        // 2b-bis) Every managed child's ACTIVE SITE apps. Kintrinsic installs
        //     Chromium so these can run resolver-pinned; that makes it a
        //     runtime, not a browser. There is no Chromium managed-policy
        //     renderer anywhere in Kintrinsic — Firefox is the browser we can
        //     govern — so a Chromium the ward can drive freely would be an
        //     unmanaged browser sitting beside a managed one. While a child has
        //     any site app in force, an unsanctioned runtime process of theirs
        //     is therefore swept.
        //
        //     Implied by turning a site app on, deliberately: a separate "also
        //     block Chromium" toggle is one a guardian can forget, and
        //     forgetting it is exactly the hole. Native learning apps do not
        //     trigger it (no Chromium involved), and unticking every site app
        //     hands the browser straight back.
        //
        //     Not gated on `cfg.subject`: a device-local learning list (an
        //     un-governed child, see `child_policy`'s precedence) materialises
        //     the same launchers and needs the same lockdown.
        let mut site_apps_by_uid: std::collections::BTreeMap<u32, Vec<charter_proto::LearningApp>> =
            std::collections::BTreeMap::new();
        // Whether a runtime exists to host them at all — three path checks,
        // read here rather than taken from the enactor's result because STATUS
        // is built before the launcher reconcile runs, and reporting last
        // tick's answer would lag a fresh `apt install chromium` by a minute.
        let site_runtime_present =
            crate::enactors::learning_apps::LearnFs::runtime_path(&learn_fs).is_some();
        // The app lock is device-wide: one probe per tick (a few file reads
        // and a two-level lstat of the trusted trees), stamped on every
        // child's STATUS below.
        let app_lock = crate::app_lock::probe(&crate::app_lock::AppLockPaths::default());
        if app_lock.reason != app_lock_last_reason {
            match &app_lock.reason {
                Some(why) => eprintln!("charterd: app lock reported NOT armed: {why}"),
                None if app_lock.armed => eprintln!("charterd: app lock armed"),
                None => {}
            }
            app_lock_last_reason = app_lock.reason.clone();
        }
        let app_lock_armed = app_lock.armed;
        for (user, _cfg) in &configs {
            let Some(uid) = uid_for_user(&passwd, user) else {
                continue;
            };
            if !roster.is_lockable(uid) {
                continue;
            }
            let mut sites: Vec<charter_proto::LearningApp> = multi
                .learning_apps(uid)
                .into_iter()
                .filter(|a| a.kind == charter_proto::LearningAppKind::Site)
                .collect();
            // §Times: an *only these* time's sites are its implied web runtime
            // — each a resolver-pinned window by this same machinery — and,
            // exactly as when any site app is in force, unsanctioned Chromium
            // is swept while the time runs. Sanctioned learning windows keep
            // surviving on top (they stay in the list).
            if let Some(t) = times_states.get(&uid).and_then(|st| {
                crate::times_routing::active_time(&st.verdict, times_by_uid.get(&uid))
            }) {
                sites.extend(crate::times_routing::time_sites(t));
            }
            if !sites.is_empty() {
                site_apps_by_uid.insert(uid, sites);
            }
        }

        // The inventory identities, for the `apps` clause's allowlist posture.
        // Computed once per tick outside the child loop — it is machine-wide.
        let inventory_pkgs: Vec<String> = inventory.iter().map(|a| a.pkg.clone()).collect();
        for (user, cfg) in &configs {
            let Some(subject) = cfg.subject.as_deref() else {
                continue; // no guardian binding → no per-child app clauses
            };
            let Some(uid) = uid_for_user(&passwd, user) else {
                continue;
            };
            // Defense-in-depth: never target a non-lockable uid (admin/root/system).
            if !roster.is_lockable(uid) {
                continue;
            }
            let clause_json = sys
                .child_clauses()
                .get_child_clause(subject, ClauseKind::AppRules.store_key())
                .ok()
                .flatten();
            let mut blocked = crate::app_rules::blocked_pkgs_now(clause_json.as_deref(), now);

            // …plus the STANDING per-app policy (the `apps` clause, kind 4) —
            // the toggles and time-boxed holds in Kintrinsic's Apps list. Stored
            // by the broker since D3 but never read here until 0.7.1, so a
            // laptop silently ignored what a phone enforced. Holds are resolved
            // inside (shared `GrantApps::effective_at`), so "allow it for an
            // hour" ends at the same instant on every platform. Fail-safe like
            // the rest: absent/malformed/paused ⇒ nothing added.
            let apps_json = sys
                .child_clauses()
                .get_child_clause(subject, ClauseKind::Apps.store_key())
                .ok()
                .flatten();
            // §Times: while a named time runs, Free time's resolved clause is
            // COMPOSED with it (`compose_apps`, shared with Android) and swept
            // by the same posture rules — an *only these* time is an
            // inventory-scoped allowlist (it is LOCKED while the inventory is
            // unknown, never run over "an empty inventory blocks nothing"), an
            // *everything except* time bans more or un-bans. `appRules`,
            // spent buckets and sanctioned learning windows apply on top,
            // unchanged, below and in the sweep.
            let named = times_states.get(&uid).and_then(|st| {
                crate::times_routing::active_time(&st.verdict, times_by_uid.get(&uid))
            });
            blocked.extend(match named {
                Some(t) => crate::apps_policy::blocked_pkgs_for_time(
                    apps_json.as_deref(),
                    t,
                    &inventory_pkgs,
                    now,
                ),
                None => crate::apps_policy::blocked_pkgs_from_apps(
                    apps_json.as_deref(),
                    &inventory_pkgs,
                    now,
                ),
            });

            // …plus any app whose BUCKET allowance is spent for today ("Play"
            // is gone → the games in it stop). This closes the bucket, NOT the
            // device: the ward keeps the rest of their day, and only these
            // apps are swept. Fail-safe: an unreadable clause caps nothing
            // (absent from the map entirely). A `time.extend`/gift grant to a
            // bucket lifts BOTH the day and week walls today (one shared pool
            // — `ExtensionLedger::apply_bucket`), so the extra is subtracted
            // from each meter before the caps are judged here — the VIEW
            // instead ADDS the same extra onto the displayed cap
            // (`groupProgressLine`/`bucket_day_remaining_secs`'s callers).
            // `spent - extra >= cap` and `spent >= cap + extra` are the same
            // inequality algebraically, so the two paths render the same
            // verdict — EXCEPT that `saturating_sub` floors `spent - extra` at
            // 0 rather than going negative when a gift exceeds what was
            // spent. That floor only reads as "still gone" if `cap` is itself
            // 0 (`0 >= 0`); `GrantBuckets::is_valid` rejects a 0-minute cap by
            // construction, so that never happens here. This dependency is
            // load-bearing: relaxing the >=1-minute floor on a bucket's cap
            // would silently reopen a screen/sweep disagreement on any bucket
            // a guardian has gifted more than its ward has yet spent.
            if let Some(body) = buckets_by_uid.get(&uid) {
                let spent = charter_schedule::spent_bucket_apps(body, |id| {
                    let extra = multi.bucket_extra(uid, id, now).unwrap_or(0);
                    charter_schedule::BucketSpent {
                        day_secs: multi
                            .app_bucket_today(uid, id, now)
                            .unwrap_or(0)
                            .saturating_sub(extra),
                        week_secs: multi
                            .app_bucket_week(uid, id, now)
                            .unwrap_or(0)
                            .saturating_sub(extra),
                    }
                });
                blocked.extend(spent);
            }

            // One tidy for all three sources, so no order of extends can leave
            // a duplicate pkg to be logged (and killed) twice.
            blocked.sort();
            blocked.dedup();
            if !blocked.is_empty() {
                blocked_by_uid.insert(uid, blocked);
            }
        }

        // §Times: the ACTIVE child's everything-except time, when it carries
        // site departures — the one thing a time changes in the machine-wide
        // web policy (`WebContentEnforcer::reconcile_with`). An only-these
        // time never touches it (per-user site windows instead).
        let web_time: Option<charter_spine::times::NamedTime> = active
            .and_then(|uid| {
                let st = times_states.get(&uid)?;
                crate::times_routing::active_time(&st.verdict, times_by_uid.get(&uid))
            })
            .filter(|t| {
                t.posture == charter_spine::times::TimePosture::EverythingExcept
                    && (!t.deny_sites.is_empty() || !t.undeny_sites.is_empty())
            })
            .cloned();

        // 3) Per-child freeze + the active child's lock screen — gated by mode.
        //    observe: log only; freeze-only: freeze without lock; enforce: full.
        if mode.applies_effects() {
            // The panel's schedule/usage block for any locked child (built here
            // — only the loop holds the policy + ledgers).
            let mut lock_infos = std::collections::BTreeMap::new();
            // §Times: per locked child, the kinds of time the panel's "Ask for
            // more time" may name, and the one it offers first.
            let mut lock_asks: std::collections::BTreeMap<u32, LockAsk> =
                std::collections::BTreeMap::new();
            for d in decisions.iter().filter(|d| d.locked) {
                if let Some(pol) = policies.iter().find(|(u, _)| *u == d.uid).map(|(_, p)| p) {
                    let st = times_states.get(&d.uid);
                    // The time-folded figure: "come back at …" names the next
                    // window that can actually RUN, not an unknown-tag one.
                    let rem = st
                        .map(|s| s.remaining)
                        .or_else(|| multi.remaining(d.uid, now));
                    let mut info = crate::lock_info::lock_info(
                        pol.schedule.as_ref(),
                        pol.budget.as_ref(),
                        rem.and_then(|r| r.next_open_secs),
                        multi.used_today(d.uid, now).unwrap_or(0),
                        now,
                    );
                    if let Some(st) = st {
                        let times = times_by_uid.get(&d.uid);
                        // "Locked until Learning time at 09:00" / "Locked
                        // today" / "Nothing is set up for this time yet" —
                        // only for a child with named times or tags.
                        if let Some((title, detail)) =
                            crate::times_routing::lock_copy(st, pol.schedule.as_ref(), times, now)
                        {
                            info.title = Some(title);
                            if detail.is_some() {
                                info.detail = detail;
                            }
                        }
                        if let Some(v) = crate::times_routing::times_view(
                            st,
                            pol.schedule.as_ref(),
                            times,
                            &[],
                            enforcement_tz_of(pol.schedule.as_ref(), pol.budget.as_ref()),
                            now,
                        ) {
                            if let (false, Some(default)) = (v.ask.is_empty(), v.ask_default) {
                                lock_asks.insert(
                                    d.uid,
                                    (
                                        v.ask.into_iter().map(|c| (c.id, c.label)).collect(),
                                        default,
                                    ),
                                );
                            }
                        }
                    }
                    if is_stand_down(d) {
                        crate::lock_info::apply_stand_down_copy(&mut info, pol.schedule.as_ref());
                    }
                    lock_infos.insert(d.uid, info);
                }
            }
            apply_child_decisions(
                &sys,
                &decisions,
                &LockSpawnCtx {
                    passwd: &passwd,
                    lock_bin: &lock_bin,
                    infos: &lock_infos,
                    asks: &lock_asks,
                    paired: broker.is_some(),
                    ask_uid: bound_ward_uid,
                    unlock_conv_key: unlock_conv_key.as_deref(),
                },
                &roster,
                &mut lock,
                mode.shows_lock(),
            )
            .await;

            // §Times: the times layer's own 10-/1-minute warnings, naming the
            // time and what follows ("then Free time" / "then locked"). They
            // replace the core's for a child whose schedule carries a tag or
            // who is in a named time (`apply_to_decision` dropped those):
            // the core counts down to Free's WINDOW end, which inside a carved
            // span is not when the ward's time ends. Sent to the active
            // child's display only, like the lock.
            for (uid, st) in &times_states {
                let tracker = times_warn.entry(*uid).or_default();
                if !st.in_play || st.remaining.locked {
                    tracker.reset();
                    continue;
                }
                let times = times_by_uid.get(uid);
                let named = crate::times_routing::active_time(&st.verdict, times);
                let key = named
                    .map(|t| t.id.as_str())
                    .unwrap_or(charter_ipc::dto::FREE_TIME_CHOICE);
                let Some(level) = tracker.observe(key, st.remaining.effective_secs) else {
                    continue;
                };
                if Some(*uid) != active {
                    continue;
                }
                let schedule = policies
                    .iter()
                    .find(|(u, _)| u == uid)
                    .and_then(|(_, p)| p.schedule.as_ref());
                let label = named
                    .map(|t| t.label.clone())
                    .unwrap_or_else(|| crate::times_routing::FREE_TIME_LABEL.to_string());
                let then = crate::times_routing::following_label(st, schedule, times);
                let (summary, body) = crate::times_routing::warning_text(
                    level,
                    &label,
                    then.as_deref(),
                    st.remaining.effective_secs,
                );
                let (display, _) = tokio::task::spawn_blocking(active_session_x)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| {
                        (
                            std::env::var("CHARTER_DISPLAY").unwrap_or_else(|_| ":0".into()),
                            None,
                        )
                    });
                notify_child(&passwd, *uid, &display, &summary, &body);
            }
            times_warn.retain(|uid, _| times_states.contains_key(uid));

            // §Times: an everything-except time's site departures re-render
            // the machine-wide web policy at the TRANSITION, on this fast
            // tick, rather than up to a minute later on the slow one.
            if matches!(mode, EnforceMode::Enforce)
                && web_time.as_ref().map(|t| t.id.clone()) != web_time_applied
            {
                match web.reconcile_with(&sys, web_time.as_ref()).await {
                    crate::web_content::WebReconcile::Failed => {
                        let _ = web.force_lock(&sys).await;
                    }
                    crate::web_content::WebReconcile::Unavailable => {}
                    _ => web_time_applied = web_time.as_ref().map(|t| t.id.clone()),
                }
            }

            // Per-app enforcement: SIGTERM any blocked app the child has open.
            // The /proc sweep + kill run on the blocking pool (like the other
            // blocking scans in this loop); skipped entirely when nothing is
            // blocked this tick. Strictly scoped to the child's own uid inside
            // the sweep (owner re-checked from /proc).
            // …and the site-app runtime lockdown, which needs the sweep even
            // when nothing is blocked: a child with educational windows in
            // force has Chromium demoted from browser to runtime.
            let mut sigtermed = Vec::new();
            if !blocked_by_uid.is_empty() || !site_apps_by_uid.is_empty() {
                let map = blocked_by_uid.clone();
                let sites = site_apps_by_uid.clone();
                let acted =
                    tokio::task::spawn_blocking(move || terminate_blocked_processes(&map, &sites))
                        .await
                        .unwrap_or_default();
                sigtermed = acted;
            }
            // Follow each SIGTERM through: killed if the sweep still finds it
            // two ticks later, and reported closed only once it has gone.
            let mut watch = std::mem::take(&mut term_watch);
            let (events, watch) = tokio::task::spawn_blocking(move || {
                let root = std::path::Path::new("/proc");
                let events = watch.tick(root, &sigtermed, |f| {
                    crate::proc_facts::kill_if_unchanged(root, f)
                });
                (events, watch)
            })
            .await
            .unwrap_or_default();
            term_watch = watch;
            for ev in events {
                match ev {
                    crate::term_watch::TermEvent::Closed { uid, pkg, pid } => eprintln!(
                        "charterd: per-app rule — closed blocked {pkg} (pid {pid}) for uid {uid}"
                    ),
                    crate::term_watch::TermEvent::Killed { uid, pkg, pid } => eprintln!(
                        "charterd: per-app rule — blocked {pkg} (pid {pid}) for uid {uid} \
                         ignored SIGTERM; sent SIGKILL"
                    ),
                }
            }
        } else {
            for line in observe_lines(&decisions, &passwd) {
                eprintln!("{line}");
            }
            // Observe mode: report the intended per-app actions without acting.
            for (uid, blocked) in &blocked_by_uid {
                for pkg in blocked {
                    eprintln!(
                        "charterd: observe — would terminate blocked app {pkg} for uid {uid}"
                    );
                }
            }
        }

        // Fast iterations end here — everything below is network/disk work on
        // the slow cadence.
        // The enforcement tick got all the way through: freeze/thaw reconciled,
        // lock driven, meters charged, state published. THAT is what the
        // watchdog keep-alive vouches for — a daemon that is merely still a
        // process is exactly the failure `WatchdogSec` exists to catch — and
        // what the stamp records for the next start to compare against.
        crate::watchdog::ping();
        stamp.record(now);

        // 4) Persist each child's accrued time AND the guardian's given
        //    minutes (restart durability). The extension snapshot was
        //    produced here and thrown away, which is what made a reboot
        //    refill a schedule gift in full and lose an approved
        //    `time.extend` outright.
        //
        //    R4-1: the first iteration to get this far saves whatever its
        //    cadence. Iteration 0 is a slow tick, so ordinarily this is the
        //    very first tick; but a skipped iteration 0 (an unreadable
        //    passwd, an admin pause) would otherwise defer the first save to
        //    the next slow tick while fast ticks charge. The first save is
        //    what trips the save guard at once on `ENOSPC`, so a reboot can
        //    hand back at most the time charged before it.
        if slow_tick || !ledgers_saved_this_run {
            ledgers_saved_this_run = true;
            let mono_secs = mono_origin.elapsed().as_secs();
            let mut saved = std::collections::BTreeSet::new();
            for (uid, usage, ext) in multi.snapshots() {
                save_child_usage(&mut usage_saves, uid, &usage, mono_secs);
                multi.set_usage_unsaved(uid, usage_saves.is_unsaved(uid));
                if save_child_extension(uid, &ext) {
                    saved.insert(uid);
                }
            }
            retire_applied_gifts(&sys, gifts_to_retire(&applied_gifts, &saved), now as u64);
        }

        if !slow_tick {
            tokio::time::sleep(fast).await;
            continue;
        }

        // 4b) Refresh the installed-app inventory when the launcher OR the
        //     managed users' own dirs moved (cheap mtime fingerprint) —
        //     STATUS below carries it. `passwd`/`roster` were already read
        //     fresh this tick, above.
        if now >= inv_retry_after {
            let homes = managed_home_dirs(&passwd, &roster);
            let previous = inv_fingerprint;
            let force = inventory.is_empty();
            // C1/N6: BOTH the fingerprint and the scan it gates run on the
            // blocking pool in one hop, under a hard budget — see the seed
            // call's comment for why each of the three layers is needed. The
            // rescan decision is made inside the closure so the fingerprint's
            // own `stat`s never touch the async executor either.
            let task = tokio::task::spawn_blocking(move || {
                let fp = crate::app_inventory::dirs_fingerprint(&homes);
                let rescanned =
                    (fp != previous || force).then(|| crate::app_inventory::scan(&homes));
                (fp, rescanned)
            });
            match inventory_within(INVENTORY_BUDGET, task).await {
                Some((fp, rescanned)) => {
                    inv_fingerprint = fp;
                    if let Some(fresh) = rescanned {
                        inventory = fresh;
                    }
                    // The scan ANSWERED — the inventory is now known, even if
                    // (legitimately) empty. See the seed's C-C comment.
                    inventory_known = true;
                }
                None => {
                    // Carry on with the inventory we already have. Enforcement
                    // continues; only the app LIST goes stale. The backoff is
                    // also what rate-limits this line to one per window — and
                    // it names no ward path, since which directory hung is
                    // information about the child's machine that a log has no
                    // business carrying.
                    inv_retry_after = now + INVENTORY_RETRY_AFTER_STALL_SECS;
                    eprintln!(
                        "charterd: app inventory did not answer within {}s — \
                         keeping the previous list, retrying in {}s",
                        INVENTORY_BUDGET.as_secs(),
                        INVENTORY_RETRY_AFTER_STALL_SECS
                    );
                }
            }
        }

        // 04-G5: the network section starts here, and it is the only part of a
        // tick that can legitimately take minutes. Every relay operation below
        // carries its own ~8s timeout and the tick runs one per operation per
        // relay, so a slow tick against several unreachable relays is ordinary
        // correct behaviour — but to `WatchdogSec` it was indistinguishable
        // from a deadlock, and the kill it triggered ran `ExecStopPost=
        // charter-recovery --thaw-all`, unfreezing every managed child. A bad
        // Wi-Fi night became a fail-open.
        //
        // So the tick vouches for itself ACROSS the wait rather than only
        // after it: once here, once between each relay operation, and once
        // when the section is done. `ping` only says "this loop is alive";
        // `record` — which is the stamp enforcement is judged by — is
        // deliberately NOT repeated, because no enforcement happens down here.
        crate::watchdog::ping();

        // 5) If paired: subscribe -> verify -> enact guardian grants (install/exec).
        //    The poll itself runs on its own task (`poller`, above); its
        //    rounds are drained and a RELEASE acted on at the top of every
        //    iteration. What is left here is noticing a round that never
        //    ends. Inline, such a round stopped the watchdog keep-alive and
        //    systemd killed (and `--thaw-all`ed) the daemon; off the loop it
        //    stalls only relay delivery, so say so — once per overrun — and
        //    count each slow tick of it as a round that reached no relay, so
        //    the guardian's STATUS shows it too.
        if let Some(p) = &poller {
            let age = p.in_flight_for();
            if crate::local_link::poll_overdue(age) {
                consecutive_unreachable = consecutive_unreachable.saturating_add(1);
                if !poll_overdue_logged {
                    poll_overdue_logged = true;
                    eprintln!(
                        "charterd: ERROR — the guardian relay poll has been running for {}s; \
                         enforcement and the local link carry on, relay delivery is stalled",
                        age.unwrap_or_default().as_secs()
                    );
                }
            } else if poll_overdue_logged && age.is_none() {
                poll_overdue_logged = false;
                eprintln!("charterd: the guardian relay poll is finishing rounds again");
            }
        }

        // 5b) STATUS feed: publish each guardian-bound child's live state to the
        //     guardian (paired only), so the Kintrinsic PWA can show time-left +
        //     lock state. Numbers/enums only (no PII); throttled to displayable
        //     state-changes + a heartbeat so it isn't a per-tick relay flood.
        //
        //     The relay publishes run on a spawned task, one batch at a time,
        //     so a slow relay set never holds up the fast tick (the local
        //     link's copy of each STATUS is offered when its wrap is built,
        //     before any relay IO). While a batch is still publishing this
        //     tick builds nothing; a finished batch's outcomes (L2 gap
        //     retirement, undelivered clock-step stamps) are applied first.
        let status_batch_due = match status_inflight.take() {
            None => true,
            Some((_, handle)) if handle.is_finished() => {
                status_overdue_logged = false;
                let outcomes = handle.await.unwrap_or_default();
                if apply_status_outcomes(&outcomes, &mut status_step_undelivered) {
                    // L2: retired after the batch in which one was accepted.
                    enforcement_gap_secs = None;
                }
                true
            }
            Some((started, handle)) => {
                if started.elapsed() >= crate::local_link::POLL_OVERDUE && !status_overdue_logged {
                    status_overdue_logged = true;
                    eprintln!(
                        "charterd: ERROR — a STATUS publish has been running for {}s; \
                         enforcement carries on, the guardian's view is stale",
                        started.elapsed().as_secs()
                    );
                }
                status_inflight = Some((started, handle));
                false
            }
        };
        if let (true, Some(stx), Some(machine)) = (status_batch_due, &status_tx, status_machine) {
            // Clauses the pairing floor refused: device-wide, so every ward's
            // STATUS carries it.
            let floor_refusals = broker.as_ref().map_or(0, |b| b.pairing_floor_refusals());
            let mut batch: Vec<(u32, String, bool, Option<u64>)> = Vec::new();
            for (uid, pol) in &policies {
                // Only a guardian-bound child (has a `subject`) gets STATUS —
                // there is a guardian to address it to.
                let subject = configs.iter().find_map(|(u, c)| {
                    if uid_for_user(&passwd, u) == Some(*uid) {
                        c.subject.as_deref().and_then(|h| PubKey::from_hex(h).ok())
                    } else {
                        None
                    }
                });
                // §Times: the time-folded breakdown — `windowLeftSecs` is the
                // span of the time in force (or its pool), and a times lock
                // reads `lockReason: 'schedule'`.
                let remaining = times_states
                    .get(uid)
                    .map(|st| st.remaining)
                    .or_else(|| multi.remaining(*uid, now));
                let (Some(subject), Some(remaining)) = (subject, remaining) else {
                    continue;
                };
                let tz = enforcement_tz_of(pol.schedule.as_ref(), pol.budget.as_ref());
                let mut status = crate::status_emit::build_status(
                    subject,
                    machine,
                    now as u64,
                    &remaining,
                    multi.used_today(*uid, now).unwrap_or(0),
                    None,
                    day_key(tz, now),
                    None,
                    pol.source,
                );
                // Say what the rule actually IS, not just how much is left.
                // Limits set on this machine were invisible to Kintrinsic, which
                // showed "time limit each day: not selected" while the device
                // enforced two hours — and gave no warning that a phone-side
                // limit would discard them wholesale. Read with `source`, these
                // tell the guardian both the rule and who set it.
                if let Some(b) = pol.budget.as_ref() {
                    if b.is_supported_version() {
                        status.daily_minutes = b.daily_minutes;
                        status.weekly_minutes = b.weekly_minutes;
                    } else {
                        // A body version this build does not implement enforces
                        // ZERO (`quota_parts_signed_pooled` checks the version
                        // before anything else, precisely so serde silently
                        // dropping renamed fields cannot read as "no caps").
                        // Reporting the raw v1-named fields here would have told
                        // the guardian "two hours a day" while the device
                        // allowed none — the readout disagreeing with the
                        // enforcer about the one number a parent reads.
                        status.daily_minutes = Some(0);
                        status.weekly_minutes = Some(0);
                    }
                }
                if pol.learning.as_ref().is_some_and(|l| !l.is_paused()) {
                    status.learning_today_secs = multi.learning_today(*uid, now);
                }
                // Say when the educational windows CANNOT open. The enactor
                // retries a missing runtime forever and used to tell nobody, so
                // a guardian ticked Khan Academy and simply nothing happened —
                // which is how it went unnoticed that learning had never worked
                // on a Chrome-only machine at all.
                status.site_runtime_missing =
                    (site_apps_by_uid.contains_key(uid) && !site_runtime_present).then_some(true);
                // 03-G5/04-G6/B4/relay-health follow-up: the same runtime
                // facts already carried on the world-readable state file, now
                // also on the guardian-facing wire. Each absent unless it is
                // actually true/non-zero, matching every other STATUS field's
                // "absent is the ordinary state" rule.
                status.paused_by_admin = enforcement_paused().then_some(true);
                status.enforcement_gap_secs = enforcement_gap_secs.map(|g| g.max(0) as u64);
                status.relay_unreachable_polls =
                    (consecutive_unreachable > 0).then_some(consecutive_unreachable);
                status.transport_unavailable = transport_unavailable.then_some(true);
                // R3-H1: the budget is held paused because the ledger will
                // not save — say why, or the guardian sees an unexplained lock.
                status.usage_unsaved = multi.usage_unsaved(*uid).then_some(true);
                // Always sent by a Linux warden (true or false): "not armed"
                // is something the guardian can act on, unlike "unknown".
                status.app_lock_armed = Some(app_lock_armed);
                // Per-bucket ("named time") progress, so the guardian's app
                // can show "Play: 22 of 60 used" instead of a blank. RAW
                // meters — not extra-adjusted — because this is the guardian's
                // own account of what was actually spent, unlike the ward's
                // view (which shows what still binds after any grant she
                // approved). Capped defensively at MAX_STATUS_GROUPS, though a
                // valid `buckets` clause can never exceed it.
                status.groups = buckets_by_uid.get(uid).map(|body| {
                    body.buckets
                        .iter()
                        .take(charter_proto::MAX_STATUS_GROUPS)
                        .map(|b| charter_proto::GroupSpent {
                            id: b.id.clone(),
                            day_secs: multi.app_bucket_today(*uid, &b.id, now).unwrap_or(0),
                            week_secs: multi.app_bucket_week(*uid, &b.id, now).unwrap_or(0),
                        })
                        .collect()
                });
                stamp_status_journals(&mut status, &multi, *uid, now, floor_refusals);
                // Capped HERE too, not only on parse. `StatusPayload::from_json`
                // truncating at MAX_STATUS_APPS protects a RECEIVER; it does
                // nothing about what this daemon puts on the wire. A ward with
                // 4096 `.desktop` files in their own writable dir (the scan's
                // per-dir cap, times one dir per managed user) would otherwise
                // inflate EVERY status emit to megabytes and push it past the
                // relay's event-size limit — costing the guardian the entire
                // status feed, time-left included, to publish an app list.
                status.apps = (!inventory.is_empty()).then(|| {
                    inventory
                        .iter()
                        .take(charter_proto::MAX_STATUS_APPS)
                        .cloned()
                        .collect()
                });
                // Unrecognised-screen-time aggregate (§2.3) — ONE number,
                // never which program it was (see AppRef/StatusPayload doc
                // comments for the privacy rule). Absent while zero so
                // payloads with nothing to report stay byte-identical.
                let unrecognised = multi.unrecognised_today(*uid, now).unwrap_or(0);
                status.unrecognised_today_secs = (unrecognised > 0).then_some(unrecognised);
                // What this machine is running, so Kintrinsic can say "update
                // available" (and afterwards, that it landed). Until this,
                // charterd reported no version at all and the laptop was
                // invisible to the guardian on that score.
                status.app_version_code = Some(crate::version::version_code());
                status.app_version_name = Some(crate::version::version_name().to_string());
                // A guardian-triggered update that has not landed, and why
                // (machine-wide, so every ward's STATUS carries it).
                status.update_health = updater.health();
                // §Times: the named time in force; absent for Free time or
                // locked, so a pre-times payload stays byte-identical.
                status.active_time = times_states.get(uid).and_then(|st| match &st.verdict {
                    crate::times_routing::Verdict::Named { id, .. } => Some(id.clone()),
                    _ => None,
                });
                // The clock went backwards since the last emit: say from where,
                // once, so the guardian takes this lower-`ts` status as current.
                status.clock_stepped_back_from = crate::status_emit::clock_stepped_back_from(
                    status_last.get(uid),
                    status.ts,
                    status_step_undelivered.get(uid).copied(),
                );
                if crate::status_emit::should_emit_status(
                    status_last.get(uid),
                    &status,
                    STATUS_HEARTBEAT_SECS,
                ) {
                    status.seq = Some(crate::status_seq::next_durable(&mut status_seq));
                    batch.push((
                        *uid,
                        status.to_json(),
                        status.enforcement_gap_secs.is_some(),
                        status.clock_stepped_back_from,
                    ));
                    status_last.insert(*uid, status);
                }
            }
            if !batch.is_empty() {
                // One relay round trip per child, each with its own timeout —
                // a family of four on four dead relays is minutes of correct
                // waiting (04-G5), which is why it is not awaited here.
                let stx = stx.clone();
                let at = now as u64;
                let handle = tokio::spawn(async move {
                    let mut outcomes = Vec::with_capacity(batch.len());
                    for (uid, json, carried_gap, stepped_from) in batch {
                        let delivered = stx.emit_status(&json, at).await;
                        outcomes.push(StatusOutcome {
                            uid,
                            delivered,
                            carried_gap,
                            stepped_from,
                        });
                    }
                    outcomes
                });
                status_inflight = Some((std::time::Instant::now(), handle));
            }
        }

        // 6) Learning-app launchers: reconcile the union of every child's
        //    active learning apps (level-triggered, inert when none).
        {
            let mut union: Vec<charter_proto::LearningApp> = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for uid in multi.uids() {
                for app in multi.learning_apps(uid) {
                    if seen.insert(app.id.clone()) {
                        union.push(app);
                    }
                }
                // §Times: every *only these* time's sites, DEFINED rather than
                // only while running, so the window is already in the menu at
                // the transition (this reconcile is slow-tick). A launcher
                // outside its time is harmless: the sweep spares only the
                // windows sanctioned for the time in force.
                for t in times_by_uid
                    .get(&uid)
                    .map(|t| t.times.as_slice())
                    .unwrap_or_default()
                {
                    for app in crate::times_routing::time_sites(t) {
                        if seen.insert(app.id.clone()) {
                            union.push(app);
                        }
                    }
                }
            }
            for act in crate::enactors::learning_apps::reconcile(&union, &mut learn_fs) {
                eprintln!("charterd: learning launcher {act:?}");
            }
        }

        // 7) Web content policy (machine-wide), fail-closed — full enforce only.
        //    The active child's everything-except time (§Times) is folded in
        //    here too, so the slow tick never undoes the fast tick's override.
        if matches!(mode, EnforceMode::Enforce) {
            match web.reconcile_with(&sys, web_time.as_ref()).await {
                crate::web_content::WebReconcile::Failed => {
                    let _ = web.force_lock(&sys).await;
                }
                crate::web_content::WebReconcile::Unavailable => {}
                _ => web_time_applied = web_time.as_ref().map(|t| t.id.clone()),
            }
        }

        // 04-G5: the network section is done. Whatever it waited on, this loop
        // came out the other side — say so before the sleep, so the next tick
        // starts with the full watchdog window ahead of it rather than with
        // whatever the relays left of it.
        crate::watchdog::ping();
        tokio::time::sleep(fast).await;
    }
}

/// What one child's STATUS publish in an off-loop batch came to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusOutcome {
    uid: u32,
    /// At least one relay accepted it.
    delivered: bool,
    /// It carried the startup enforcement-gap figure (L2).
    carried_gap: bool,
    /// Its `clockSteppedBackFrom` stamp, if any.
    stepped_from: Option<u64>,
}

/// Apply a finished STATUS batch: an undelivered clock-step stamp is carried
/// until one lands, a delivered one clears it. Returns whether a STATUS that
/// carried the enforcement gap was accepted (the gap is then retired, L2).
fn apply_status_outcomes(
    outcomes: &[StatusOutcome],
    step_undelivered: &mut std::collections::HashMap<u32, u64>,
) -> bool {
    let mut gap_delivered = false;
    for o in outcomes {
        if o.delivered && o.carried_gap {
            gap_delivered = true;
        }
        match (o.delivered, o.stepped_from) {
            (false, Some(from)) => {
                step_undelivered.insert(o.uid, from);
            }
            (true, _) => {
                step_undelivered.remove(&o.uid);
            }
            (false, None) => {}
        }
    }
    gap_delivered
}

/// Where the local link keeps its outbox and last good guardian address: the
/// daemon's state dir, the one that holds the machine key
/// (`/var/lib/charter`).
fn link_state_dir(key_path: &str) -> std::path::PathBuf {
    std::path::Path::new(key_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/charter"))
}

/// At start: approvals made before an upgrade get the store's current modes,
/// and any shared entry from before per-ward storage is named in the journal
/// (it keeps working for every ward until withdrawn).
async fn reassert_approved_store() {
    use charter_sys::effects::ApprovedExecStore as _;
    match RealApprovedExecStore::default().reassert().await {
        Ok(shared) if !shared.is_empty() => eprintln!(
            "charterd: {} approved program(s) from before per-child approvals stay \
             available to every child, as it is not recorded whose they were ({}); \
             `charterd --withdraw-approved <sha256>` withdraws one",
            shared.len(),
            shared.join(", ")
        ),
        Ok(_) => {}
        Err(e) => eprintln!("charterd: could not re-assert the approved store's modes: {e}"),
    }
}

/// The guardian pressed Disconnect and the release authenticated (S7), on the
/// relay poll or the local link. The pairing and every clause are already off
/// disk (and the broker refuses anything further, on either route); what is
/// left is a running daemon holding stale in-memory authority.
///
/// Restart rather than unwind in place, the same way scan-to-pair does in the
/// other direction: charterd comes back up through its UNPAIRED arm,
/// `ExecStopPost=charter-recovery --thaw-all` lifts the freeze on the way
/// out, and there is no half-released state for anyone to reason about.
fn restart_after_release(
    poller: Option<&crate::local_link::BrokerPoller>,
    link: Option<&charter_link::WardLink>,
) {
    eprintln!(
        "charterd: guardian RELEASE applied — this device is no longer managed; \
         restarting unpaired"
    );
    if let Some(p) = poller {
        p.abort();
    }
    if let Some(l) = link {
        l.shutdown();
    }
    let _ = std::process::Command::new("systemctl")
        .args(["try-restart", "charterd.service"])
        .status();
}

/// Meters the AWAKE seconds between enforcement-loop iterations.
///
/// `observe(now, suspended)` takes the wall clock and the cumulative
/// suspended-time counter (`Clock::suspended_secs`, i.e. boottime − monotonic)
/// and returns the seconds to charge: the wall delta minus whatever part of it
/// the machine spent in S3 sleep / hibernate — a closed lid pauses the ward's
/// meter instead of eating his budget. The result is clamped to
/// 4 × poll interval so a wall-clock step (or any accounting surprise) is
/// never credited as a burst of active screen time; the first observation
/// charges 0.
struct AwakeCharge {
    max_elapsed: i64,
    /// (wall unix secs, cumulative suspended secs) at the previous iteration.
    last: Option<(i64, i64)>,
}

impl AwakeCharge {
    fn new(poll_interval_secs: u64) -> Self {
        AwakeCharge {
            max_elapsed: (poll_interval_secs.max(1) as i64).saturating_mul(4),
            last: None,
        }
    }

    fn observe(&mut self, now: i64, suspended: i64) -> u64 {
        let charged = match self.last {
            Some((prev_now, prev_suspended)) => {
                let slept = (suspended - prev_suspended).max(0);
                (now - prev_now - slept).clamp(0, self.max_elapsed)
            }
            None => 0,
        };
        self.last = Some((now, suspended));
        charged as u64
    }
}

/// Parse a `buckets` clause body. Fail-safe by design: `None` on absent or
/// unparseable JSON, and the caller then caps nothing — a cap we cannot read
/// must never confiscate an app the ward is entitled to. (`learning` fails the
/// other way, to Screen, because there an error must never make time free.)
fn parse_buckets(json: Option<&str>) -> Option<charter_schedule::GrantBuckets> {
    let body: charter_schedule::GrantBuckets = serde_json::from_str(json?).ok()?;
    body.is_valid().then_some(body)
}

/// Where a gift's minutes should land.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GiftRoute {
    /// A named-times gift (`groupId` set): tops up that bucket's own pool.
    Bucket(String),
    /// A plain gift (every gift before named-times, and any gift still
    /// addressed to the whole device): the ordinary whole-device dimension.
    Dimension(charter_schedule::Dimension),
    /// A typed gift (§Times, `time` set): tops up that named time's own pool.
    /// Whether the device defines the id is decided where the pools are run
    /// (`times_routing::state_for`): an unknown id enacts no extra time.
    Time(String),
}

/// Decide a gift's route, pure so the routing rule is unit-tested without a
/// live enforcer: a `groupId` naming a bucket that actually EXISTS in `buckets`
/// (the ward's current, valid `buckets` clause) always wins — a named-times
/// gift never falls back to the whole-device pool just because the child
/// also happens to be schedule-locked. A `groupId` naming a bucket that does
/// NOT exist (deleted since the gift was authored, or no buckets clause at
/// all) must not make the gift vanish — "Mum gave me time and nothing
/// happened" is exactly the failure this guards against — so it falls back
/// to the whole-device pool, generously, exactly like a groupId-less gift.
/// Absent `groupId` (or an unknown one) behaves EXACTLY as every gift did
/// before named-times — minutes on the budget pool, unless the child is
/// currently locked BY THE SCHEDULE (a closed window), in which case only a
/// schedule extension can actually unlock them.
///
/// §Times: a gift carrying `time` buys THAT time — its own pool, run as that
/// time — and never Free's whole-device pool, which would unlock the device as
/// Free time instead of the posture the guardian chose. A live bucket still
/// wins (bucket routing beats `time`, as on a `time.extend`). An untyped gift
/// routes exactly as before.
fn gift_route(
    body: &charter_proto::GiftBody,
    lock_reason: Option<charter_schedule::LockReason>,
    buckets: Option<&charter_schedule::GrantBuckets>,
) -> GiftRoute {
    let dimension_fallback = || {
        GiftRoute::Dimension(match lock_reason {
            Some(charter_schedule::LockReason::Schedule) => charter_schedule::Dimension::Schedule,
            _ => charter_schedule::Dimension::Budget,
        })
    };
    if let Some(group_id) = body.group_id.as_deref() {
        let exists = buckets.is_some_and(|b| b.buckets.iter().any(|bk| bk.id == group_id));
        if exists {
            return GiftRoute::Bucket(group_id.to_string());
        }
    }
    match body.time.as_deref() {
        Some(time_id) => GiftRoute::Time(time_id.to_string()),
        None => dimension_fallback(),
    }
}

/// Build one named bucket's ward-facing view from its cap and this tick's
/// usage. `day_used` is the RAW day meter (never extra-adjusted), so "Play:
/// 22 of 60 used" always shows what was actually spent; `spent` is ALSO raw
/// (day/week totals exactly as metered, never extra-adjusted) — `extra` is
/// added onto the CAP instead, so the remainders count down honestly through
/// a granted surplus rather than freezing.
///
/// M-4 (2026-08-03, hardware-proven): the previous shape subtracted `extra`
/// from `spent` before judging the caps. That saturates at zero for as long
/// as `spent < extra`, which reads as "still exactly at the base cap" for the
/// entire time the ward is spending the granted surplus — "15m of 15m left"
/// sat frozen through 18m24s of continuous play after a 30-minute gift on a
/// spent 15-minute bucket, even though enforcement correctly allowed the
/// extra time. Adding `extra` to the cap instead means `remaining` moves on
/// every tick from the moment the grant lands, reaching 0 only once the
/// FULL cap-plus-extra has actually been spent — the same "cap + today's
/// extra" phrasing Kintrinsic's guardian-side fix (commit c078faa) already
/// uses for the equivalent freeze on her side.
///
/// A paused set still meters (the picture stays honest) but caps nothing: day
/// fields read `0` (the established day discipline — paired with
/// `capped: false`) and week fields read `-1`, the same "not set" sentinel
/// `budget_week_seconds`/`week_remaining_seconds` use everywhere else, so a
/// week field is never misread as "the week is used up" when nothing is
/// actually capped.
fn bucket_view(
    b: &charter_schedule::AppBucket,
    paused: bool,
    day_used: u64,
    spent: charter_schedule::BucketSpent,
    extra: u64,
) -> charter_ipc::dto::BucketView {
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
    charter_ipc::dto::BucketView {
        id: b.id.clone(),
        label: b.label.clone(),
        used_seconds: day_used,
        // The BINDING wall (whichever axis is tightest), not just the day
        // axis: a weekly-only bucket has NO day limit at all, and showing
        // the day figure here would read "0m left / capped" while real
        // week-minutes remain (colliding with `limit_seconds == 0` meaning
        // "paused" — dto.rs). `day_limit.or(week_limit)` so a day-only
        // bucket keeps showing its day wall unchanged, and a weekly-only
        // bucket shows its real (week) wall instead of a phantom zero.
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_finished_status_batch_retires_the_gap_and_settles_clock_step_stamps() {
        use super::{apply_status_outcomes, StatusOutcome};
        let o = |uid, delivered, carried_gap, stepped_from| StatusOutcome {
            uid,
            delivered,
            carried_gap,
            stepped_from,
        };
        let mut undelivered = std::collections::HashMap::from([(2u32, 900u64)]);
        // Nothing carried the gap and got through: the gap stays.
        assert!(!apply_status_outcomes(
            &[o(1, false, true, Some(500)), o(3, true, false, None)],
            &mut undelivered
        ));
        assert_eq!(undelivered.get(&1), Some(&500), "carried until one lands");
        assert_eq!(undelivered.get(&2), Some(&900), "untouched");
        // A delivered STATUS clears its child's stamp; a delivered one that
        // carried the gap retires it.
        assert!(apply_status_outcomes(
            &[o(1, true, true, Some(500)), o(2, true, false, None)],
            &mut undelivered
        ));
        assert!(undelivered.is_empty());
    }

    /// Two gifts filed in one poll both land in the ward's ledger, and each
    /// stays live (re-applied as a no-op) until it is retired once that
    /// ledger is saved.
    #[test]
    fn every_live_gift_is_applied_and_retired_only_when_asked() {
        use charter_spine::child_policy::{EffectivePolicy, PolicySource};
        use charter_spine::multi_child::MultiChildEnforcer;
        use charter_sys::SystemLayer as _;
        const UID: u32 = 1001;
        const NOW: i64 = 1_782_691_200 + 20 * 3600;
        let subject = "bb".repeat(32);
        let sys = charter_sys::MockSystem::new(NOW as u64);
        for (id, minutes) in [("a", 10), ("b", 20)] {
            let gift = serde_json::json!({
                "v": 1, "issuedAt": NOW - 60, "id": id, "minutes": minutes,
                "expiresAt": NOW + 3600,
            });
            assert!(charter_spine::gifts::record_pending_gift(
                sys.child_clauses(),
                &subject,
                &gift,
                NOW as u64
            )
            .unwrap());
        }
        let schedule: charter_schedule::GrantSchedule = serde_json::from_str(
            r#"{"v":1,"tz":"Etc/UTC","weekly":{"mon":[{"start":"16:00","end":"19:00"}]},"issuedAt":1}"#,
        )
        .unwrap();
        let mut multi = MultiChildEnforcer::new();
        multi.sync(
            &[(
                UID,
                EffectivePolicy {
                    schedule: Some(schedule),
                    budget: None,
                    learning: None,
                    source: PolicySource::Guardian,
                },
            )],
            NOW,
            |_| (None, None),
        );
        let applied = super::apply_live_gifts(&sys, &mut multi, UID, &subject, NOW, None, None);
        assert_eq!(applied, ["a", "b"]);
        let ledger = |m: &MultiChildEnforcer| m.snapshots().into_iter().next().unwrap().2;
        let first = ledger(&multi);
        assert!(first.contains("gift:a") && first.contains("gift:b"));
        // Not yet retired: read again, applied again, the ledger unchanged.
        let again = super::apply_live_gifts(&sys, &mut multi, UID, &subject, NOW, None, None);
        assert_eq!(again, ["a", "b"]);
        assert_eq!(ledger(&multi), first);
        super::retire_applied_gifts(&sys, vec![(subject.clone(), "a".into())], NOW as u64);
        let left = super::apply_live_gifts(&sys, &mut multi, UID, &subject, NOW, None, None);
        assert_eq!(left, ["b"]);
    }

    /// Two accounts on one guardian's subject both hold a gift: it is
    /// retired only once both their ledgers are saved.
    #[test]
    fn a_shared_gift_is_retired_only_once_every_ledger_holding_it_is_saved() {
        use std::collections::{BTreeMap, BTreeSet};
        let g = |s: &str, id: &str| (s.to_string(), id.to_string());
        let applied: BTreeMap<u32, Vec<(String, String)>> = BTreeMap::from([
            (1001, vec![g("shared", "a"), g("own", "b")]),
            (1002, vec![g("shared", "a")]),
        ]);
        let first_only = super::gifts_to_retire(&applied, &BTreeSet::from([1001]));
        assert_eq!(first_only, vec![g("own", "b")]);
        assert!(super::gifts_to_retire(&applied, &BTreeSet::from([1002])).is_empty());
        let both = super::gifts_to_retire(&applied, &BTreeSet::from([1001, 1002]));
        assert_eq!(both, vec![g("own", "b"), g("shared", "a")]);
    }

    /// STATUS carries the ward's chargeable minutes (the guardian pools them
    /// into USAGE_SYNC) and the pairing floor's refusals, each absent while
    /// there is nothing to say.
    #[test]
    fn status_carries_chargeable_minutes_and_pairing_floor_refusals() {
        use charter_spine::child_policy::{EffectivePolicy, PolicySource};
        use charter_spine::multi_child::MultiChildEnforcer;
        const UID: u32 = 1001;
        const NOW: i64 = 1_782_691_200 + 17 * 3600;
        let mut status = crate::status_emit::build_status(
            charter_primitives::PubKey::from_hex(&"11".repeat(32)).expect("subject"),
            charter_primitives::PubKey::from_hex(&"22".repeat(32)).expect("machine"),
            NOW as u64,
            &charter_schedule::Remaining {
                schedule_secs: 60,
                budget_secs: 120,
                effective_secs: 60,
                extension_secs: 0,
                locked: false,
                reason: None,
                next_open_secs: None,
                budget_day_secs: 120,
                budget_week_secs: -1,
            },
            0,
            None,
            "2026-06-29".into(),
            None,
            PolicySource::Guardian,
        );
        let mut multi = MultiChildEnforcer::new();
        multi.sync(
            &[(
                UID,
                EffectivePolicy {
                    schedule: None,
                    budget: None,
                    learning: None,
                    source: PolicySource::Guardian,
                },
            )],
            NOW,
            |_| (None, None),
        );
        super::stamp_status_journals(&mut status, &multi, UID, NOW, 0);
        assert_eq!(status.chargeable_minutes_today, None);
        assert_eq!(status.pairing_floor_refusals, None);

        multi.tick(Some(UID), NOW, 0);
        multi.tick(Some(UID), NOW + 60, 60);
        super::stamp_status_journals(&mut status, &multi, UID, NOW + 60, 3);
        assert!(status.active_minutes_today.is_some());
        assert_eq!(
            status.chargeable_minutes_today,
            multi.chargeable_minutes_today_b64(UID, NOW + 60)
        );
        assert!(status.chargeable_minutes_today.is_some());
        assert_eq!(status.pairing_floor_refusals, Some(3));
    }

    #[test]
    fn the_link_keeps_its_state_beside_the_machine_key() {
        use super::link_state_dir;
        assert_eq!(
            link_state_dir("/var/lib/charter/machine.key"),
            std::path::PathBuf::from("/var/lib/charter")
        );
        assert_eq!(
            link_state_dir("machine.key"),
            std::path::PathBuf::from("/var/lib/charter")
        );
    }

    #[test]
    #[cfg(feature = "mock")]
    fn loading_a_trotters_pairing_repairs_and_persists_only_its_relays() {
        use charter_sys::{persistence::PairingStore, MockSystem, SystemLayer};
        let sys = MockSystem::new(100);
        let json = serde_json::json!({
            "guardian_pubkey": "ab".repeat(32), "machine": "cd".repeat(32),
            "subject_pubkey": "ef".repeat(32), "audit_transparency": true,
            "paired_at": 100, "relays": ["wss://relay.trotters.cc", "wss://family.example"],
        });
        sys.pairing().save(&json.to_string()).unwrap();
        let pairing = super::load_pairing(&sys).unwrap();
        assert_eq!(pairing.guardian_pubkey.to_hex(), "ab".repeat(32));
        assert_eq!(pairing.subject_pubkey.to_hex(), "ef".repeat(32));
        assert!(pairing.audit_transparency);
        assert_eq!(pairing.paired_at, 100);
        assert_eq!(pairing.relays_updated_at, Some(0));
        assert!(pairing
            .relays
            .contains(&"wss://relay.trotters.cc".to_string()));
        assert!(pairing.relays.contains(&"wss://family.example".to_string()));
        for relay in charter_transport::relay_config::default_relays() {
            assert!(pairing.relays.contains(&relay));
        }
        let saved: charter_transport::Pairing =
            serde_json::from_str(&sys.pairing().load().unwrap().unwrap()).unwrap();
        assert_eq!(saved, pairing);
        assert_eq!(super::load_pairing(&sys), Some(pairing));
    }

    // ---- kill sweep: find_blocked_hit (honest attribution) -----------------

    fn minecraft_jvm_cmdline() -> Vec<String> {
        vec![
            "java".into(),
            "-cp".into(),
            "/home/kid/.minecraft/libs/x.jar".into(),
            "net.minecraft.client.main.Main".into(),
        ]
    }

    /// The kill sweep's blocked set includes a bare/renamed-launcher JVM by
    /// its `cmdline:` identity alone, with NO launcher ancestor in the tree
    /// at all (`lookup` returns `None` for everything) — proving the sweep
    /// does not depend on ancestry for this identity form the way it must
    /// for a path-named launcher.
    #[test]
    fn the_kill_sweeps_blocked_set_includes_a_bare_cmdline_identity() {
        let pkgs = vec!["cmdline:net.minecraft.client.main.Main".to_string()];
        let cmdline = minecraft_jvm_cmdline();
        let joined = cmdline.join(" ");
        let no_ancestor = |_: u32| None;
        assert_eq!(
            super::find_blocked_hit(
                &pkgs,
                4242,
                Some("/usr/lib/jvm/java-21-openjdk/bin/java"),
                Some("java"),
                &cmdline,
                &joined,
                None,
                no_ancestor,
            ),
            Some("cmdline:net.minecraft.client.main.Main")
        );
    }

    /// An unrelated Java program must never be swept just because Minecraft
    /// is blocked — the whole reason `cmdline:` names the game's own main
    /// class rather than `java` itself.
    #[test]
    fn the_kill_sweep_spares_an_unrelated_java_process() {
        let pkgs = vec!["cmdline:net.minecraft.client.main.Main".to_string()];
        let cmdline = vec![
            "java".to_string(),
            "-jar".to_string(),
            "/opt/foo/foo.jar".to_string(),
        ];
        let joined = cmdline.join(" ");
        let no_ancestor = |_: u32| None;
        assert_eq!(
            super::find_blocked_hit(
                &pkgs,
                99,
                Some("/usr/lib/jvm/java-21-openjdk/bin/java"),
                Some("java"),
                &cmdline,
                &joined,
                None,
                no_ancestor,
            ),
            None
        );
    }

    /// A Wayland session can never satisfy the Xorg search, and the freeze
    /// lands regardless — so the failure must name itself rather than read as
    /// a transient miss. Everything else keeps the ordinary message.
    #[test]
    fn a_wayland_session_is_named_in_the_log_not_reported_as_a_generic_miss() {
        let note = super::display_protocol_note(Some("wayland")).expect("wayland is named");
        assert!(note.contains("WAYLAND"));
        // The two things a reader must learn: apps still freeze, and the ward
        // is left without the panel or the ask.
        assert!(note.contains("frozen"));
        assert!(note.contains("ask for more time"));
        // Case and stray whitespace come from loginctl, not from us.
        assert!(super::display_protocol_note(Some(" Wayland\n")).is_some());
        // x11 / tty / absent are the ordinary miss.
        assert!(super::display_protocol_note(Some("x11")).is_none());
        assert!(super::display_protocol_note(Some("tty")).is_none());
        assert!(super::display_protocol_note(None).is_none());
    }

    /// H1: only the display manager's root Xorg names the display. A ward
    /// process calling itself `Xorg` (argv is theirs to set) fails on real
    /// uid; a root-owned `Xvfb` the ward launched fails on the name; a
    /// ward-owned binary named `Xorg` fails on the owner.
    #[test]
    fn only_a_root_run_root_owned_xorg_is_trusted() {
        use std::path::Path;
        let xorg = Path::new("/usr/lib/xorg/Xorg");
        assert!(super::is_trusted_xorg(Some(0), Some(xorg), Some(0)));
        assert!(super::is_trusted_xorg(
            Some(0),
            Some(Path::new("/usr/bin/Xorg")),
            Some(0)
        ));
        // Upgraded under a running server: the mapped inode is still root's.
        assert!(super::is_trusted_xorg(
            Some(0),
            Some(Path::new("/usr/lib/xorg/Xorg (deleted)")),
            Some(0)
        ));
        // The ward's own process, whatever it is called.
        assert!(!super::is_trusted_xorg(Some(1000), Some(xorg), Some(0)));
        // A ward-owned binary named Xorg, even if somehow run as root.
        assert!(!super::is_trusted_xorg(
            Some(0),
            Some(Path::new("/managed/ward/bin/Xorg")),
            Some(1000)
        ));
        // Root-owned, but not the display manager's server.
        assert!(!super::is_trusted_xorg(
            Some(0),
            Some(Path::new("/usr/bin/Xvfb")),
            Some(0)
        ));
        assert!(!super::is_trusted_xorg(
            Some(0),
            Some(Path::new("/usr/bin/Xorg.wrap")),
            Some(0)
        ));
        // Any unknown is untrusted.
        assert!(!super::is_trusted_xorg(None, Some(xorg), Some(0)));
        assert!(!super::is_trusted_xorg(Some(0), None, Some(0)));
        assert!(!super::is_trusted_xorg(Some(0), Some(xorg), None));
    }

    #[test]
    fn real_uid_is_the_first_field_of_the_uid_line() {
        let status = "Name:\tXorg\nState:\tS (sleeping)\nUid:\t1000\t0\t0\t0\nGid:\t0\t0\t0\t0\n";
        // A setuid binary's EFFECTIVE uid is 0; the REAL uid is the caller's.
        assert_eq!(super::real_uid_from_status(status), Some(1000));
        assert_eq!(super::real_uid_from_status("Uid:\t0\t0\t0\t0\n"), Some(0));
        assert_eq!(super::real_uid_from_status("Name:\tx\n"), None);
        assert_eq!(super::real_uid_from_status("Uid:\tnope\n"), None);
    }

    #[test]
    fn parse_xorg_auth_arg_extracts_the_cookie_path() {
        let args: Vec<String> =
            "/usr/lib/xorg/Xorg -core :1 -seat seat0 -auth /var/run/lightdm/root/:1 -nolisten tcp vt8"
                .split(' ')
                .map(String::from)
                .collect();
        assert_eq!(
            super::parse_xorg_auth_arg(&args).as_deref(),
            Some("/var/run/lightdm/root/:1")
        );
        // No -auth arg -> None (fall through to the next resolver).
        let no_auth: Vec<String> = "/usr/lib/xorg/Xorg :0"
            .split(' ')
            .map(String::from)
            .collect();
        assert_eq!(super::parse_xorg_auth_arg(&no_auth), None);
    }

    #[test]
    fn display_from_xorg_args_finds_the_bare_display_arg() {
        let args: Vec<String> =
            "/usr/lib/xorg/Xorg -core :1 -seat seat0 -auth /var/run/lightdm/root/:1 -nolisten tcp vt8"
                .split(' ')
                .map(String::from)
                .collect();
        // ":1" is picked, not the ":1" suffix inside the -auth path.
        assert_eq!(super::display_from_xorg_args(&args).as_deref(), Some(":1"));
        let none: Vec<String> = "/usr/lib/xorg/Xorg -core vt8"
            .split(' ')
            .map(String::from)
            .collect();
        assert_eq!(super::display_from_xorg_args(&none), None);
    }

    #[test]
    fn lock_text_uses_level_reason_not_just_the_edge_effect() {
        use crate::child_policy::PolicySource;
        use crate::multi_child::ChildDecision;
        // The panel usually spawns ticks AFTER the lock edge: effects are
        // empty, but the level-state reason must still pick the right copy.
        let d = ChildDecision {
            uid: 1002,
            active: true,
            locked: true,
            reason: Some(charter_schedule::LockReason::Schedule),
            effects: vec![],
            source: PolicySource::DeviceOnly,
        };
        assert_eq!(super::lock_text(&d).0, "Outside allowed hours");
        // Only a stand-down is one no ask can lift, whether the reason comes
        // from the level state or only from the lock edge.
        assert!(!super::is_stand_down(&d));
        let sd = ChildDecision {
            reason: Some(charter_schedule::LockReason::StandDown),
            ..d.clone()
        };
        assert!(super::is_stand_down(&sd));
        let edge = ChildDecision {
            reason: None,
            effects: vec![super::EnforcerEffect::ShowLock(
                charter_schedule::LockReason::StandDown,
            )],
            ..d.clone()
        };
        assert!(super::is_stand_down(&edge));
        // No reason anywhere -> the generic fallback.
        let bare = ChildDecision {
            reason: None,
            effects: vec![],
            ..d
        };
        assert_eq!(super::lock_text(&bare).0, "Time's up");
    }

    #[test]
    fn a_stand_down_card_offers_no_ask_in_any_time() {
        let times: super::LockAsk = (
            vec![("learning".into(), "Project\ttime".into())],
            "learning".into(),
        );
        let env = |paired, sd, user, ask| super::lock_ask_env(paired, sd, user, ask);
        // An ordinary lock offers it, typed when the child has times.
        let ordinary = env(true, false, Some("sam"), Some(&times));
        let keys: Vec<&str> = ordinary.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            keys,
            [
                "CHARTER_LOCK_CAN_ASK",
                "CHARTER_LOCK_USER",
                "CHARTER_LOCK_ASK_TIMES",
                "CHARTER_LOCK_ASK_DEFAULT"
            ]
        );
        assert_eq!(ordinary[2].1, "learning\tProject time");
        assert!(!env(true, false, Some("sam"), None).is_empty());
        // A stand-down offers none, with or without times, paired or not.
        assert!(env(true, true, Some("sam"), Some(&times)).is_empty());
        assert!(env(true, true, Some("sam"), None).is_empty());
        // The old gates still hold.
        assert!(env(false, false, Some("sam"), Some(&times)).is_empty());
        assert!(env(true, false, None, None).is_empty());
    }

    #[test]
    fn only_the_bound_ward_is_offered_an_ask_and_the_asker_is_credited() {
        use super::{credit_uid, may_ask};
        assert!(may_ask(true, Some(1001), 1001));
        assert!(!may_ask(true, Some(1001), 1002));
        assert!(!may_ask(true, None, 1001));
        assert!(!may_ask(false, Some(1001), 1001));
        let lockable = |u: u32| u == 1001 || u == 1002;
        assert_eq!(credit_uid(Some(1002), lockable, 1001), 1002);
        assert_eq!(credit_uid(None, lockable, 1001), 1001);
        assert_eq!(credit_uid(Some(0), lockable, 1001), 1001);
    }

    #[test]
    fn a_ward_frozen_behind_the_lock_is_not_charged() {
        use super::charge_while_frozen;
        use charter_schedule::Activity;
        assert_eq!(
            charge_while_frozen(Activity::Active, true),
            Activity::FrozenByCharter
        );
        assert!(!charge_while_frozen(Activity::Active, true).counts());
        assert_eq!(
            charge_while_frozen(Activity::Active, false),
            Activity::Active
        );
        assert_eq!(charge_while_frozen(Activity::Idle, false), Activity::Idle);
    }

    #[test]
    fn vt_switching_goes_off_only_once_the_lock_holds_input() {
        use super::{hold_step, HoldStep};
        assert_eq!(hold_step(true, true, false, false), HoldStep::LockVt);
        assert_eq!(hold_step(true, true, true, true), HoldStep::LockVt);
        assert_eq!(hold_step(true, false, false, false), HoldStep::Wait);
        // No lock up: nothing to rescue, and VT switching stays on.
        assert_eq!(hold_step(false, false, true, true), HoldStep::Wait);
        assert_eq!(hold_step(false, true, true, true), HoldStep::Wait);
    }

    #[test]
    fn a_thaw_only_follows_a_reported_failure_to_break_the_grab() {
        use super::{hold_step, HoldStep};
        // Not holding, but the lock is still breaking the grab: no thaw.
        assert_eq!(hold_step(true, false, false, true), HoldStep::Wait);
        // Breaking failed: thaw when the back-off allows.
        assert_eq!(hold_step(true, false, true, true), HoldStep::Rescue);
        assert_eq!(hold_step(true, false, true, false), HoldStep::Wait);
    }

    #[test]
    fn only_the_locks_own_dead_vt_counts_as_stranded() {
        use super::is_stranded;
        // The lock's VT lost its X: stranded.
        assert!(is_stranded(Some(7), Some(7), &[8]));
        // A text console someone switched to: left alone.
        assert!(!is_stranded(Some(3), Some(7), &[7]));
        assert!(!is_stranded(Some(3), Some(7), &[8]));
        // A live X in front: fine.
        assert!(!is_stranded(Some(8), Some(7), &[8]));
        // Lock VT unknown: any VT without X, as before.
        assert!(is_stranded(Some(3), None, &[7]));
    }

    #[test]
    fn grab_rescues_back_off_to_a_minute() {
        use super::{Duration, GrabRescue};
        let t0 = std::time::Instant::now();
        let mut r = GrabRescue::default();
        assert!(r.due(t0));
        r.record(t0);
        assert!(!r.due(t0 + Duration::from_secs(3)));
        assert!(r.due(t0 + Duration::from_secs(4)));
        let mut gaps = Vec::new();
        for _ in 0..8 {
            r.record(t0);
            gaps.push(r.gap.as_secs());
        }
        assert_eq!(gaps, vec![8, 16, 32, 60, 60, 60, 60, 60]);
        r.reset();
        assert!(r.due(t0));
    }

    #[test]
    fn the_holding_report_sets_the_flag() {
        let (holding, failed) = lock_reports("echo starting; echo holding-input");
        assert!(holding);
        assert!(!failed);
    }

    fn lock_reports(script: &str) -> (bool, bool) {
        use super::{watch_lock_reports, Command};
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let mut child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (holding, failed) = (AtomicBool::new(false), AtomicBool::new(false));
        watch_lock_reports(child.stdout.take().unwrap(), &holding, &failed);
        let _ = child.wait();
        (holding.load(SeqCst), failed.load(SeqCst))
    }

    #[test]
    fn lost_and_break_failed_reports_are_followed() {
        assert_eq!(
            lock_reports("echo holding-input; echo lost-input"),
            (false, false)
        );
        assert_eq!(
            lock_reports("echo holding-input; echo lost-input; echo break-failed"),
            (false, true)
        );
        // Taking the input again clears an earlier failure.
        assert_eq!(
            lock_reports("echo break-failed; echo holding-input"),
            (true, false)
        );
    }

    #[test]
    fn a_running_lock_is_replaced_when_it_flips_to_or_from_a_stand_down() {
        assert!(super::running_lock_is_current(
            (1002, false, &[]),
            1002,
            false,
            &[]
        ));
        assert!(super::running_lock_is_current(
            (1002, true, &[]),
            1002,
            true,
            &[]
        ));
        // Schedule card up, then the stand-down lands (and the reverse).
        assert!(!super::running_lock_is_current(
            (1002, false, &[]),
            1002,
            true,
            &[]
        ));
        assert!(!super::running_lock_is_current(
            (1002, true, &[]),
            1002,
            false,
            &[]
        ));
        // Another child's lock is never this child's.
        assert!(!super::running_lock_is_current(
            (1003, false, &[]),
            1002,
            false,
            &[]
        ));
        // A named time added or removed: the card's choices are refreshed.
        let before = vec![("CHARTER_LOCK_ASK_TIMES", "free\tFree time".to_string())];
        let after = vec![(
            "CHARTER_LOCK_ASK_TIMES",
            "free\tFree time\nhomework\tHomework".to_string(),
        )];
        assert!(super::running_lock_is_current(
            (1002, false, &before),
            1002,
            false,
            &before
        ));
        assert!(!super::running_lock_is_current(
            (1002, false, &before),
            1002,
            false,
            &after
        ));
    }

    #[test]
    fn vt_from_xorg_args_parses_the_vt_number() {
        let args: Vec<String> =
            "/usr/lib/xorg/Xorg -core :1 -seat seat0 -auth /var/run/lightdm/root/:1 -nolisten tcp vt8 -novtswitch"
                .split(' ')
                .map(String::from)
                .collect();
        assert_eq!(super::vt_from_xorg_args(&args), Some(8));
        // No vtN arg -> None ("-novtswitch" must not parse as a VT).
        let none: Vec<String> = "/usr/lib/xorg/Xorg :0 -novtswitch"
            .split(' ')
            .map(String::from)
            .collect();
        assert_eq!(super::vt_from_xorg_args(&none), None);
    }

    #[test]
    fn user_for_uid_reverses_the_passwd_lookup() {
        let passwd = "root:x:0:0::/root:/bin/bash\nchild:x:1002:1002::/home/child:/bin/bash\n";
        assert_eq!(super::user_for_uid(passwd, 1002).as_deref(), Some("child"));
        assert_eq!(super::user_for_uid(passwd, 9999), None);
    }

    #[test]
    fn awake_charge_meters_wall_time_between_ticks() {
        let mut c = super::AwakeCharge::new(10);
        assert_eq!(c.observe(1000, 0), 0); // first observation: no baseline
        assert_eq!(c.observe(1002, 0), 2); // normal 2s fast tick
        assert_eq!(c.observe(1015, 0), 13); // a slow iteration still fully charged
    }

    #[test]
    fn awake_charge_does_not_bill_a_suspend_gap() {
        let mut c = super::AwakeCharge::new(10);
        c.observe(1000, 0);
        // Lid closed for an hour: wall +3605, of which 3600 suspended.
        // Only the 5 awake seconds around the sleep edges are charged.
        assert_eq!(c.observe(1000 + 3605, 3600), 5);
        // And the next ordinary tick is back to normal.
        assert_eq!(c.observe(1000 + 3607, 3600), 2);
    }

    #[test]
    fn awake_charge_clamps_clock_steps_both_ways() {
        let mut c = super::AwakeCharge::new(10);
        c.observe(1000, 0);
        assert_eq!(c.observe(90_000, 0), 40); // forward step: at most 4x poll
        assert_eq!(c.observe(500, 0), 0); // backward step: never negative

        // A suspended counter that (impossibly) ran backwards is ignored:
        assert_eq!(c.observe(503, -7), 3);
    }

    #[test]
    fn notify_argv_runs_notify_send_as_the_child_in_their_session() {
        let argv = super::notify_argv("child", 1002, ":0", "Kintrinsic", "10 minutes left");
        // Runs as the child, with their session display + bus, critical urgency.
        assert_eq!(argv[0], "runuser");
        assert!(argv.contains(&"child".to_string()));
        assert!(argv.iter().any(|a| a == "DISPLAY=:0"));
        assert!(argv
            .iter()
            .any(|a| a == "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1002/bus"));
        assert!(argv.iter().any(|a| a == "notify-send"));
        assert!(argv.contains(&"10 minutes left".to_string()));
    }

    #[test]
    fn challenge_from_bytes_maps_into_the_unambiguous_alphabet() {
        // Indices into "ABCDEFGHJKLMNPQRSTUVWXYZ23456789": 0=A, 8=J, 24=2, 31=9.
        assert_eq!(super::challenge_from_bytes(&[0, 8, 24, 31]), "AJ29");
        // The byte is reduced `% 32`, so 32 wraps back to index 0 ('A').
        assert_eq!(super::challenge_from_bytes(&[32, 40]), "AJ");
        // Every produced char is in the alphabet — no ambiguous 0/O/1/I.
        let s = super::challenge_from_bytes(&[3, 200, 77, 255]);
        assert_eq!(s.chars().count(), 4);
        assert!(s.bytes().all(|b| super::CHALLENGE_ALPHABET.contains(&b)));
    }

    #[test]
    fn random_challenge_is_four_alphabet_chars() {
        // /dev/urandom is present on the test host; if a sandbox hid it, `None`
        // is a valid (graceful) outcome — the lock keeps its device-only escape.
        if let Some(ch) = super::random_challenge() {
            assert_eq!(ch.chars().count(), 4);
            assert!(ch.bytes().all(|b| super::CHALLENGE_ALPHABET.contains(&b)));
        }
    }

    // ---- gift routing (§2 of the named-times wiring) ----------------------

    fn typed_gift(time: &str) -> charter_proto::GiftBody {
        charter_proto::GiftBody {
            time: Some(time.into()),
            ..gift(None)
        }
    }

    /// §Times: a typed gift buys its own time's pool — never Free's
    /// whole-device pool, locked or not — and a live bucket still wins.
    #[test]
    fn a_typed_gift_routes_to_its_time_and_never_to_free_time() {
        for lock in [
            None,
            Some(charter_schedule::LockReason::Schedule),
            Some(charter_schedule::LockReason::Budget),
        ] {
            assert_eq!(
                super::gift_route(&typed_gift("learning"), lock, None),
                super::GiftRoute::Time("learning".into())
            );
        }
        let live = buckets_with(vec![play_bucket(Some(60), None)]);
        let both = charter_proto::GiftBody {
            group_id: Some("play".into()),
            ..typed_gift("learning")
        };
        assert_eq!(
            super::gift_route(&both, None, Some(&live)),
            super::GiftRoute::Bucket("play".into())
        );
    }

    /// §Times: a gift naming a time the device does not define enacts NO extra
    /// time — not Free time, not anything — however long it sits there.
    #[test]
    fn a_gift_for_an_unknown_time_gives_no_extra_time() {
        use crate::child_policy::{EffectivePolicy, PolicySource};
        use crate::multi_child::MultiChildEnforcer;
        const UID: u32 = 1001;
        // Mon 2026-06-29 20:00 UTC: outside the only window.
        const NOW: i64 = 1_782_691_200 + 20 * 3600;
        let schedule: charter_schedule::GrantSchedule = serde_json::from_str(
            r#"{"v":1,"tz":"Etc/UTC","weekly":{"mon":[{"start":"16:00","end":"19:00"}]},"issuedAt":1}"#,
        )
        .unwrap();
        let mut multi = MultiChildEnforcer::new();
        multi.sync(
            &[(
                UID,
                EffectivePolicy {
                    schedule: Some(schedule.clone()),
                    budget: None,
                    learning: None,
                    source: PolicySource::Guardian,
                },
            )],
            NOW,
            |_| (None, None),
        );
        multi.tick(Some(UID), NOW, 0);
        let times = crate::times_routing::parse_times(Some(
            r#"{"v":1,"issuedAt":1,"times":[{"id":"learning","label":"Learning time","posture":"everythingExcept"}]}"#,
        ));
        let g = typed_gift("chores");
        let super::GiftRoute::Time(id) =
            super::gift_route(&g, Some(charter_schedule::LockReason::Schedule), None)
        else {
            panic!("typed gift must route to its time");
        };
        assert!(multi.apply_time_extension(UID, NOW, &format!("gift:{}", g.id), 30, &id));
        let st = crate::times_routing::state_for(
            &multi,
            Some(&schedule),
            None,
            times.as_ref(),
            true,
            None,
            UID,
            NOW,
        )
        .unwrap();
        assert!(
            st.remaining.locked,
            "an unknown time's gift unlocks nothing"
        );
        assert_eq!(
            multi.remaining(UID, NOW).unwrap().extension_secs,
            0,
            "and Free gains nothing"
        );
    }

    fn gift(group_id: Option<&str>) -> charter_proto::GiftBody {
        charter_proto::GiftBody {
            v: 1,
            issued_at: 1,
            id: "g1".into(),
            minutes: 15,
            expires_at: 9_999_999_999,
            group_id: group_id.map(String::from),
            time: None,
        }
    }

    fn play_bucket(daily: Option<u16>, weekly: Option<u16>) -> charter_schedule::AppBucket {
        charter_schedule::AppBucket {
            id: "play".into(),
            label: "Play".into(),
            apps: vec!["mc".into()],
            daily_minutes: daily,
            weekly_minutes: weekly,
        }
    }

    fn buckets_with(bs: Vec<charter_schedule::AppBucket>) -> charter_schedule::GrantBuckets {
        charter_schedule::GrantBuckets {
            v: 1,
            buckets: bs,
            paused: None,
            week_start: None,
            tz: "UTC".into(),
            issued_at: 1,
        }
    }

    #[test]
    fn a_gift_with_a_group_id_always_routes_to_that_bucket() {
        // Even while the child is schedule-locked, a named-times gift never
        // falls back to the whole-device pool — it targets exactly the
        // bucket the guardian named, as long as that bucket actually exists.
        let live = buckets_with(vec![play_bucket(Some(60), None)]);
        assert_eq!(
            super::gift_route(
                &gift(Some("play")),
                Some(charter_schedule::LockReason::Schedule),
                Some(&live)
            ),
            super::GiftRoute::Bucket("play".into())
        );
        assert_eq!(
            super::gift_route(&gift(Some("play")), None, Some(&live)),
            super::GiftRoute::Bucket("play".into())
        );
    }

    #[test]
    fn a_gift_to_a_deleted_group_falls_back_to_the_whole_device_pool() {
        // The gift names "play", but the ward's CURRENT buckets clause has
        // no such bucket (deleted since the gift was authored) — and a
        // second case with no buckets clause at all. Both must fall back
        // exactly like a groupId-less gift, never vanish.
        let other_only = buckets_with(vec![play_bucket(Some(60), None)]);
        assert_eq!(
            super::gift_route(&gift(Some("reading")), None, Some(&other_only)),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Budget)
        );
        assert_eq!(
            super::gift_route(
                &gift(Some("reading")),
                Some(charter_schedule::LockReason::Schedule),
                Some(&other_only)
            ),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Schedule)
        );
        assert_eq!(
            super::gift_route(&gift(Some("play")), None, None),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Budget),
            "no buckets clause at all is the same as an unknown group"
        );
    }

    #[test]
    fn a_gift_without_a_group_id_routes_exactly_as_before() {
        // Byte-identical to pre-named-times behaviour: budget pool by
        // default, schedule pool only when a closed window is the block.
        assert_eq!(
            super::gift_route(&gift(None), None, None),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Budget)
        );
        assert_eq!(
            super::gift_route(
                &gift(None),
                Some(charter_schedule::LockReason::Budget),
                None
            ),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Budget)
        );
        assert_eq!(
            super::gift_route(
                &gift(None),
                Some(charter_schedule::LockReason::Schedule),
                None
            ),
            super::GiftRoute::Dimension(charter_schedule::Dimension::Schedule)
        );
    }

    /// A gift landing on the whole-device pool (whether groupId-less or a
    /// fallback from a deleted group) is idempotent by its `gift:{id}`
    /// reqId, exactly like every other extension — the same seam
    /// `MultiChildEnforcer::apply_extension` already guarantees.
    #[test]
    fn a_gift_to_a_deleted_group_lands_as_device_time_idempotently() {
        use crate::child_policy::{EffectivePolicy, PolicySource};
        use crate::multi_child::MultiChildEnforcer;

        const UID: u32 = 1001;
        const NOW: i64 = 1_704_499_200; // any weekday noon-ish instant

        let mut multi = MultiChildEnforcer::new();
        multi.sync(
            &[(
                UID,
                EffectivePolicy {
                    schedule: None,
                    budget: None,
                    learning: None,
                    source: PolicySource::DeviceOnly,
                },
            )],
            NOW,
            |_| (None, None),
        );

        let g = gift(Some("reading")); // "reading" does not exist below
        let live = buckets_with(vec![play_bucket(Some(60), None)]);
        let reqid = format!("gift:{}", g.id);
        let route = super::gift_route(&g, None, Some(&live));
        assert_eq!(
            route,
            super::GiftRoute::Dimension(charter_schedule::Dimension::Budget)
        );
        let super::GiftRoute::Dimension(dim) = route else {
            unreachable!()
        };

        assert!(
            multi.apply_extension(UID, NOW, &reqid, 15, dim),
            "first application lands on the whole-device budget pool"
        );
        assert!(
            !multi.apply_extension(UID, NOW, &reqid, 15, dim),
            "a replay of the SAME reqId does not double-credit"
        );
        assert_eq!(multi.remaining(UID, NOW).unwrap().extension_secs, 15 * 60);
    }

    // ---- bucket view assembly (§3 of the named-times wiring) --------------

    fn spent(day_secs: u64, week_secs: u64) -> charter_schedule::BucketSpent {
        charter_schedule::BucketSpent {
            day_secs,
            week_secs,
        }
    }

    #[test]
    fn a_paused_set_reports_no_day_limit_and_unset_week_fields() {
        // Paused caps NOTHING, but still meters: `used_seconds` shows the raw
        // spend, day fields read 0 (the established discipline, paired with
        // capped:false), and week fields read -1 ("not set"), never 0 — the
        // same sentinel `budget_week_seconds` uses everywhere else.
        let b = play_bucket(Some(60), Some(300));
        let v = super::bucket_view(&b, true, 40 * 60, spent(40 * 60, 200 * 60), 0);
        assert_eq!(v.used_seconds, 40 * 60, "raw usage still shown");
        assert_eq!(v.limit_seconds, 0);
        assert_eq!(v.remaining_seconds, 0);
        assert_eq!(v.week_limit_seconds, -1);
        assert_eq!(v.week_remaining_seconds, -1);
        assert!(!v.spent);
        assert!(!v.capped);
    }

    #[test]
    fn an_unpaused_daily_only_bucket_leaves_week_fields_unset() {
        // No weekly cap on this bucket at all: week fields read -1, not 0.
        let b = play_bucket(Some(60), None);
        let v = super::bucket_view(&b, false, 20 * 60, spent(20 * 60, 20 * 60), 0);
        assert_eq!(v.limit_seconds, 60 * 60);
        assert_eq!(v.remaining_seconds, 40 * 60);
        assert_eq!(v.week_limit_seconds, -1);
        assert_eq!(v.week_remaining_seconds, -1);
        assert!(v.capped);
    }

    #[test]
    fn a_weekly_cap_reports_the_binding_remainder_not_the_day_axis() {
        let b = play_bucket(Some(60), Some(300));
        // 20m today (headroom on the day axis ALONE) but the week is fully
        // spent: `remaining_seconds` must report the BINDING remainder
        // (min of the two axes), so it reads 0 right alongside `spent`
        // being true — never a positive "time left" next to "spent".
        let v = super::bucket_view(&b, false, 20 * 60, spent(20 * 60, 300 * 60), 0);
        assert_eq!(v.limit_seconds, 60 * 60, "the day limit is still shown");
        assert_eq!(v.week_limit_seconds, 300 * 60);
        assert_eq!(v.week_remaining_seconds, 0);
        assert_eq!(
            v.remaining_seconds, 0,
            "the week wall binds even though the day axis alone has room"
        );
        assert!(v.spent);
    }

    /// A weekly-ONLY bucket (no daily cap at all) has no day wall to show —
    /// `limit_seconds`/`remaining_seconds` must fall back to the WEEK wall
    /// instead of reading 0 (which collides with "paused") while real
    /// week-minutes remain.
    #[test]
    fn a_weekly_only_bucket_shows_the_week_wall_as_its_limit() {
        let b = play_bucket(None, Some(300));
        let v = super::bucket_view(&b, false, 40 * 60, spent(40 * 60, 100 * 60), 0);
        assert_eq!(v.limit_seconds, 300 * 60);
        assert_eq!(v.remaining_seconds, 200 * 60);
        assert_eq!(v.week_limit_seconds, 300 * 60);
        assert_eq!(v.week_remaining_seconds, 200 * 60);
        assert!(v.capped);
        assert!(!v.spent);
    }

    /// M-4: a gifted bucket must count down HONESTLY through the surplus,
    /// never freeze at the base cap. 15m cap + a 30m extra = 45m total; as
    /// raw spend climbs through the 15m..45m surplus band, `remaining_seconds`
    /// must move on every tick and reach 0 only once the full 45m is spent —
    /// not the moment the base 15m cap alone is reached (hardware-proven
    /// "15m of 15m left" frozen for 18m24s of play, 2026-08-03).
    #[test]
    fn a_gifted_bucket_counts_down_honestly_through_the_surplus_and_never_freezes() {
        let b = play_bucket(Some(15), None);
        let extra = 30 * 60; // a 30-minute gift on top of the 15m cap

        // 5 minutes into the surplus (20m raw spend, cap+extra = 45m).
        let v1 = super::bucket_view(&b, false, 20 * 60, spent(20 * 60, 20 * 60), extra);
        assert_eq!(
            v1.limit_seconds,
            45 * 60,
            "the shown cap grows by the extra"
        );
        assert_eq!(v1.remaining_seconds, 25 * 60);
        assert!(
            !v1.spent,
            "must not read spent while the surplus is unspent"
        );

        // 10 minutes into the surplus (25m raw spend) — the clock must have
        // MOVED, never sat pinned at the base-cap remainder from v1's tick.
        let v2 = super::bucket_view(&b, false, 25 * 60, spent(25 * 60, 25 * 60), extra);
        assert_eq!(v2.remaining_seconds, 20 * 60);
        assert!(
            v2.remaining_seconds < v1.remaining_seconds,
            "remaining must move between two ticks inside the surplus region: {v1:?} -> {v2:?}"
        );

        // At exactly the BASE cap alone (15m raw spend) — the old, buggy
        // shape read `spent: true, remaining: 0` here; with a live extra this
        // must still show 30m left and NOT read spent.
        let v_at_cap = super::bucket_view(&b, false, 15 * 60, spent(15 * 60, 15 * 60), extra);
        assert!(
            !v_at_cap.spent,
            "must not read spent at the base cap alone while extra remains: {v_at_cap:?}"
        );
        assert_eq!(v_at_cap.remaining_seconds, 30 * 60);

        // Only once the FULL cap+extra (45m) is spent does it reach 0/spent.
        let v_full = super::bucket_view(&b, false, 45 * 60, spent(45 * 60, 45 * 60), extra);
        assert_eq!(v_full.remaining_seconds, 0);
        assert!(v_full.spent);
    }

    // ---- the enforcer wiring end to end (weekly wall + extra) -------------

    const YOUNGER: u32 = 1001;

    fn play_group(daily: Option<u16>, weekly: Option<u16>) -> charter_schedule::GrantBuckets {
        charter_schedule::GrantBuckets {
            v: 2,
            buckets: vec![play_bucket(daily, weekly)],
            paused: None,
            week_start: None,
            tz: "UTC".into(),
            issued_at: 1,
        }
    }

    /// Reproduces the exact extra-adjusted closure the enforcement loop feeds
    /// `spent_bucket_apps` (see the `blocked_by_uid` build, ~1740), against a
    /// live `MultiChildEnforcer` — proving the wiring, not re-proving
    /// `spent_bucket_apps` itself (already covered in `charter-schedule`).
    fn blocked_now(
        multi: &crate::multi_child::MultiChildEnforcer,
        uid: u32,
        body: &charter_schedule::GrantBuckets,
        now: i64,
    ) -> Vec<String> {
        charter_schedule::spent_bucket_apps(body, |id| {
            let extra = multi.bucket_extra(uid, id, now).unwrap_or(0);
            charter_schedule::BucketSpent {
                day_secs: multi
                    .app_bucket_today(uid, id, now)
                    .unwrap_or(0)
                    .saturating_sub(extra),
                week_secs: multi
                    .app_bucket_week(uid, id, now)
                    .unwrap_or(0)
                    .saturating_sub(extra),
            }
        })
    }

    #[test]
    fn the_weekly_wall_closes_the_bucket_while_daily_headroom_remains() {
        use crate::child_policy::{EffectivePolicy, PolicySource};
        use crate::multi_child::MultiChildEnforcer;

        // A Monday 00:00 UTC start, so two consecutive days stay in the same
        // (Mon-start) week. Fully unconstrained on schedule/budget: this test
        // is about the app-bucket meter + sweep, which credit and judge
        // independently of the whole-device dimensions.
        const MON_0000: i64 = 1_704_067_200; // 2024-01-01 00:00 UTC, a Monday
        let policy = EffectivePolicy {
            schedule: None,
            budget: None,
            learning: None,
            source: PolicySource::DeviceOnly,
        };

        let mut multi = MultiChildEnforcer::new();
        multi.sync(&[(YOUNGER, policy)], MON_0000, |_| (None, None));
        let body = play_group(Some(60), Some(90)); // 60m/day, 90m/week — id "play"
                                                   // Monday: 50 minutes of Play (well under the 60m daily cap).
        multi.tick_attributed(
            Some(YOUNGER),
            MON_0000 + 3600,
            50 * 60,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        // Tuesday: 45 more minutes — the day's OWN total (45m) still has
        // headroom against the 60m daily cap, but the week's running total
        // (50+45=95m) has now blown the 90m weekly cap.
        let tue = MON_0000 + 24 * 3600 + 3600;
        multi.tick_attributed(
            Some(YOUNGER),
            tue,
            45 * 60,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        assert_eq!(multi.app_bucket_today(YOUNGER, "play", tue), Some(45 * 60));
        assert_eq!(multi.app_bucket_week(YOUNGER, "play", tue), Some(95 * 60));

        assert_eq!(
            blocked_now(&multi, YOUNGER, &body, tue),
            vec!["mc".to_string()],
            "the weekly wall alone must close the bucket"
        );

        // A 10-minute grant (via the same seam the gift/time.extend routing
        // uses) lifts BOTH walls today: day 45-10=35 (<60, open) and week
        // 95-10=85 (<90, open) — the whole bucket re-opens.
        assert!(multi.apply_bucket_extension(YOUNGER, tue, "req-extra", 10, "play"));
        assert!(
            blocked_now(&multi, YOUNGER, &body, tue).is_empty(),
            "the extra must re-open BOTH walls, not just the one that bit"
        );
        // Idempotent: replaying the same reqId does not stack another 10m.
        assert!(!multi.apply_bucket_extension(YOUNGER, tue, "req-extra", 10, "play"));
    }

    /// Reproduces the exact raw-spent + extra dataflow the tick loop feeds
    /// `bucket_view` (see the `view.buckets` build, ~1889) against a live
    /// `MultiChildEnforcer` — the same "prove the wiring" pattern as
    /// `blocked_now`, but for the ward's own display instead of the sweep.
    fn ward_view_now(
        multi: &crate::multi_child::MultiChildEnforcer,
        uid: u32,
        b: &charter_schedule::AppBucket,
        paused: bool,
        now: i64,
    ) -> charter_ipc::dto::BucketView {
        let day_used = multi.app_bucket_today(uid, &b.id, now).unwrap_or(0);
        let week_used = multi.app_bucket_week(uid, &b.id, now).unwrap_or(0);
        let extra = multi.bucket_extra(uid, &b.id, now).unwrap_or(0);
        let spent = charter_schedule::BucketSpent {
            day_secs: day_used,
            week_secs: week_used,
        };
        super::bucket_view(b, paused, day_used, spent, extra)
    }

    /// M-4 end to end: a real `MultiChildEnforcer` ticking real play time
    /// through a real `apply_bucket_extension` grant must show the SAME
    /// honest, moving countdown the pure `bucket_view` test above proves —
    /// this is the actual production wiring, not a re-statement of it.
    #[test]
    fn a_real_bucket_gift_counts_down_honestly_through_the_surplus() {
        use crate::child_policy::{EffectivePolicy, PolicySource};
        use crate::multi_child::MultiChildEnforcer;

        const MON_0000: i64 = 1_704_067_200; // 2024-01-01 00:00 UTC, a Monday
        let policy = EffectivePolicy {
            schedule: None,
            budget: None,
            learning: None,
            source: PolicySource::DeviceOnly,
        };
        let mut multi = MultiChildEnforcer::new();
        multi.sync(&[(YOUNGER, policy)], MON_0000, |_| (None, None));
        let b = play_bucket(Some(15), None); // 15m/day cap, id "play"

        // Spend the whole 15m cap.
        multi.tick_attributed(
            Some(YOUNGER),
            MON_0000 + 15 * 60,
            15 * 60,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        let before = ward_view_now(&multi, YOUNGER, &b, false, MON_0000 + 15 * 60);
        assert!(before.spent, "the base cap alone must read spent");
        assert_eq!(before.remaining_seconds, 0);

        // A 30-minute gift lifts the wall; the ward keeps playing INTO it.
        assert!(multi.apply_bucket_extension(YOUNGER, MON_0000 + 15 * 60, "req-gift", 30, "play"));
        let t1 = MON_0000 + 15 * 60 + 5 * 60; // 5m into the surplus
        multi.tick_attributed(
            Some(YOUNGER),
            t1,
            5 * 60,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        let v1 = ward_view_now(&multi, YOUNGER, &b, false, t1);
        assert!(
            !v1.spent,
            "must not read spent while the surplus is unspent"
        );
        assert_eq!(v1.remaining_seconds, 25 * 60, "45m total - 20m spent");

        let t2 = t1 + 5 * 60; // 10m into the surplus
        multi.tick_attributed(
            Some(YOUNGER),
            t2,
            5 * 60,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        let v2 = ward_view_now(&multi, YOUNGER, &b, false, t2);
        assert!(
            v2.remaining_seconds < v1.remaining_seconds,
            "the clock must MOVE between two ticks inside the surplus, never freeze: \
             {v1:?} -> {v2:?}"
        );
        assert_eq!(v2.remaining_seconds, 20 * 60);

        // Only after the FULL 45m (cap+extra) is spent does it hit 0/spent.
        let t3 = MON_0000 + 15 * 60 + 30 * 60;
        multi.tick_attributed(
            Some(YOUNGER),
            t3,
            (t3 - t2) as u64,
            charter_schedule::Bucket::Screen,
            Some("play"),
            false,
        );
        let v3 = ward_view_now(&multi, YOUNGER, &b, false, t3);
        assert_eq!(v3.remaining_seconds, 0);
        assert!(v3.spent);
    }
}

#[cfg(test)]
mod vt_heal_tests {
    use super::*;

    /// A locked session that ends under the VT lock takes the whole display
    /// with it: the display manager cannot claim a VT for a greeter, so no X
    /// exists to switch TO and the heal finds nothing, silently, forever. Robin's
    /// laptop sat black for over three minutes on 2026-07-27 with the power
    /// button as the only way out.
    #[test]
    fn a_run_of_no_x_eventually_restarts_the_display_manager() {
        assert!(!should_restart_dm(0), "the first miss must just wait");
        assert!(
            !should_restart_dm(VT_HEAL_GIVE_UP_TICKS - 1),
            "a greeter still starting must not be interrupted"
        );
        assert!(should_restart_dm(VT_HEAL_GIVE_UP_TICKS));
        assert!(should_restart_dm(u8::MAX), "and it must stay decided");
    }

    /// A FAILED display-manager restart must not clear the heal — that
    /// recreates the original permanent black screen with exactly one log
    /// line. But it cannot re-arm forever either: on a box where the
    /// `display-manager` alias doesn't resolve, an unbounded retry is a
    /// restart storm every ~10s all night.
    #[test]
    fn a_failed_dm_restart_keeps_the_heal_armed_but_not_forever() {
        // Success: done, stand down the heal.
        assert!(!heal_stays_armed(true, 1));
        // Failure with retries left: stay armed for another round of misses.
        assert!(heal_stays_armed(false, 1));
        assert!(heal_stays_armed(false, VT_HEAL_MAX_DM_RESTARTS - 1));
        // Failure at the cap: concede — loudly, but only once per lock.
        assert!(!heal_stays_armed(false, VT_HEAL_MAX_DM_RESTARTS));
        assert!(!heal_stays_armed(false, u8::MAX));
    }

    /// Long enough to outlast a normal greeter respawn, short enough that a
    /// person staring at a black screen is not left concluding it is dead.
    #[test]
    fn the_give_up_window_is_seconds_not_minutes() {
        let secs = u32::from(VT_HEAL_GIVE_UP_TICKS) * 2; // the 2s fast tick
        assert!((6..=20).contains(&secs), "give-up window was {secs}s");
    }
}

/// N6: the app-inventory scan must never be able to stall the enforcement
/// loop. `spawn_blocking` alone does not achieve that — the tick still awaits
/// the handle — so the budget in [`inventory_within`] is the layer that
/// actually contains a hung ward-controlled path.
#[cfg(test)]
mod inventory_budget_tests {
    use super::*;

    /// The ordinary case: a scan that answers is used.
    #[tokio::test]
    async fn a_scan_that_answers_is_used() {
        let got = inventory_within(
            Duration::from_secs(5),
            std::future::ready(Ok::<u8, tokio::task::JoinError>(7)),
        )
        .await;
        assert_eq!(got, Some(7));
    }

    /// A scan that NEVER returns — a `stat`/`read_dir` on a ward-mounted hung
    /// FUSE filesystem at `~/.local/share/applications`, which takes no
    /// privilege to set up — must give the tick its thread back. Before the
    /// budget existed this `.await` never completed: no lock, no sweep, no
    /// STATUS, indefinitely, which is the C1 DoS with an extra step. The test
    /// itself would hang without the fix, so a regression fails loudly rather
    /// than quietly passing.
    #[tokio::test]
    async fn a_scan_that_never_answers_gives_the_tick_its_thread_back() {
        let hung = std::future::pending::<Result<u8, tokio::task::JoinError>>();
        let got = inventory_within(Duration::from_millis(20), hung).await;
        assert_eq!(
            got, None,
            "a hung scan must yield 'no answer', so the caller keeps the \
             previous inventory and carries on enforcing"
        );
    }

    /// A PANICKED scan task is the same answer as a hung one. It used to be
    /// an `.expect()`, i.e. a ward-writable directory could take the whole
    /// daemon down.
    #[tokio::test]
    async fn a_panicking_scan_does_not_take_the_daemon_down() {
        let task = tokio::task::spawn_blocking(|| panic!("scan blew up"));
        assert_eq!(inventory_within(Duration::from_secs(5), task).await, None);
    }

    /// Hours a PERMANENTLY hung path takes to exhaust a blocking pool of
    /// `pool` threads when retried every `retry_secs`. A timed-out
    /// `spawn_blocking` task cannot be cancelled — dropping the handle
    /// detaches it and the thread stays parked on the hung path for good — so
    /// the retry window, not the timeout, is what bounds the leak.
    fn hours_to_exhaust(pool: i64, retry_secs: i64) -> i64 {
        pool * retry_secs / 3600
    }

    #[test]
    fn the_stall_backoff_cannot_exhaust_the_blocking_pool() {
        const POOL: i64 = 512; // tokio's default max_blocking_threads
        const FAST_TICK_SECS: i64 = 2;
        // Retrying on every fast tick would burn the whole pool inside an
        // hour — which is exactly why a backoff window exists at all.
        assert!(hours_to_exhaust(POOL, FAST_TICK_SECS) < 1);
        // With the real window, a permanently wedged path costs a thread a
        // day rather than the daemon.
        let hours = hours_to_exhaust(POOL, INVENTORY_RETRY_AFTER_STALL_SECS);
        assert!(hours >= 24, "pool would be exhausted in {hours}h");
    }

    /// The budget is about STALENESS, not patience: a real scan is
    /// milliseconds, so the app list may lag a few seconds, never minutes.
    #[test]
    fn the_budget_is_seconds_not_minutes() {
        let secs = INVENTORY_BUDGET.as_secs();
        assert!((1..=10).contains(&secs), "budget was {secs}s");
    }

    // ---- D3: unknown inventory ≠ empty inventory ---------------------------

    /// A timed-out seed leaves the inventory UNKNOWN. (Mutating
    /// `inventory_answered` to a bare `true` — which is exactly what an
    /// inlined `.is_some()` invites a refactor to do — must fail here.)
    #[test]
    fn a_timed_out_seed_leaves_the_inventory_unknown() {
        let answered: Option<(u64, Vec<charter_proto::status::AppRef>)> = Some((0, Vec::new()));
        let timed_out: Option<(u64, Vec<charter_proto::status::AppRef>)> = None;
        assert!(
            inventory_answered(&answered),
            "a scan that answered is known"
        );
        assert!(
            !inventory_answered(&timed_out),
            "a scan that never answered must NOT count as known"
        );
        // …and an EMPTY answer is still an answer: a device with no launchers
        // is a real, knowable state, not the hung-FUSE one.
        assert!(inventory_answered(&answered));
    }

    /// **The hole, reproduced end to end.** A ward wedges the seed scan (hung
    /// FUSE at `~/.local/share/applications`, no privilege), reboots, then
    /// `flatpak install --user`s a GOVERNED learning app id. If the unknown
    /// inventory were passed to `classify` as an empty set, §2.4's gate would
    /// read "nothing is user-installed" and hand over free learning time —
    /// permanently, since every retry times out and backs off 300 s.
    ///
    /// This is the composition the mutation survived before: it asserts the
    /// VERDICT, not the flag, so flipping `inventory_answered` to `true` (or
    /// `user_installed_for_classify` to always-`Some`) fails right here.
    #[test]
    fn an_unknown_inventory_never_hands_a_user_flatpak_free_time() {
        let learning = [charter_proto::LearningApp {
            id: "gcompris".into(),
            label: "GCompris".into(),
            kind: charter_proto::LearningAppKind::Native,
            domains: vec![],
            url: None,
            exec: Some("org.kde.gcompris".into()),
            trusted: false,
            free: None,
        }];
        // The impostor: a genuine, root-owned bwrap running the governed app
        // id — indistinguishable from a system flatpak by the process alone.
        let impostor = crate::focus::FocusedProcess {
            home: None,
            cmdline: vec!["/usr/bin/bwrap".into(), "org.kde.gcompris".into()],
            exe: Some("/usr/bin/bwrap".into()),
            exe_uid: Some(0),
            cgroup: None,
            pid: 0,
            untampered: Some(true),
        };

        // Seed timed out ⇒ unknown ⇒ the arm fails CLOSED.
        let unknown = user_installed_for_classify(inventory_answered(&None::<()>), &[]);
        assert_eq!(unknown, None, "an unanswered scan must not become a set");
        assert_eq!(
            crate::focus::classify(&impostor, &learning, unknown.as_ref()),
            charter_schedule::Bucket::Screen,
            "an unknown inventory must never grant the §2.4 free-time exemption"
        );

        // Contrast: a scan that ANSWERED, finding nothing user-installed, is
        // a real state and does grant it (this is the pre-existing rule, and
        // proves the test above is not passing for a trivial reason).
        let known_empty = user_installed_for_classify(inventory_answered(&Some(())), &[]);
        assert_eq!(known_empty, Some(std::collections::BTreeSet::new()));
        assert_eq!(
            crate::focus::classify(&impostor, &learning, known_empty.as_ref()),
            charter_schedule::Bucket::Learning
        );
    }

    // ---- 03-G5: a recovery pause expires ----

    /// Back-date a file's mtime by `secs`, so the pause can be aged without
    /// waiting four hours for it. A NEGATIVE `secs` dates it FORWARD, which is
    /// how the future-stamp case (03-G5) is reached without touching the
    /// machine's clock.
    fn age_file(path: &str, secs: i64) {
        let now = std::time::SystemTime::now();
        let when = if secs >= 0 {
            now - std::time::Duration::from_secs(secs as u64)
        } else {
            now + std::time::Duration::from_secs(secs.unsigned_abs())
        };
        let unix = when
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as libc::time_t;
        let tv = libc::timeval {
            tv_sec: unix,
            tv_usec: 0,
        };
        let times = [tv, tv];
        let c = std::ffi::CString::new(path).expect("path");
        // SAFETY: a NUL-terminated path and a two-element `timeval` array,
        // exactly as `utimes(2)` wants.
        let rc = unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) };
        assert_eq!(rc, 0, "utimes failed on {path}");
    }

    /// A pause had no expiry at all: it self-healed only on reboot, so on a
    /// box nobody reboots, one click left a child with no limits indefinitely
    /// while the guardian's app kept showing the last pre-pause numbers.
    ///
    /// One test, because `CHARTER_PAUSE_FLAG` is process-global.
    #[test]
    fn a_recovery_pause_is_honoured_then_lapses_and_can_be_reissued() {
        let dir = std::env::temp_dir().join(format!("charterd-pause-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create");
        let flag = dir.join("paused").to_string_lossy().into_owned();
        std::env::set_var("CHARTER_PAUSE_FLAG", &flag);

        assert!(!enforcement_paused(), "no flag, no pause");

        std::fs::write(&flag, "").expect("write flag");
        assert!(enforcement_paused(), "a fresh pause is honoured");

        // Just inside the window.
        age_file(&flag, PAUSE_MAX_SECS - 60);
        assert!(enforcement_paused(), "a pause under 4h is still in force");
        assert!(std::path::Path::new(&flag).exists());

        // Past it: the pause lapses AND the flag is cleared, so it cannot
        // quietly re-assert itself on the next tick.
        age_file(&flag, PAUSE_MAX_SECS + 60);
        assert!(!enforcement_paused(), "a pause over 4h has lapsed");
        assert!(
            !std::path::Path::new(&flag).exists(),
            "the lapsed flag is removed, not merely ignored"
        );
        assert!(!enforcement_paused(), "and it stays lapsed");

        // Re-issuing is one click, and it refreshes the whole window.
        std::fs::write(&flag, "").expect("re-issue");
        assert!(enforcement_paused());

        // 03-G5 follow-up: a flag stamped in the FUTURE used to read as
        // age=None (`SystemTime::elapsed` errors on a future mtime) and
        // age=None is a LIVE pause — so `touch -d "next year"` produced a
        // pause that could never age out. It lapses, and the flag is cleared.
        age_file(&flag, -(PAUSE_FUTURE_SLACK_SECS + 600));
        assert!(
            !enforcement_paused(),
            "a pause stamped in the future is a bogus stamp, not an immortal pause"
        );
        assert!(
            !std::path::Path::new(&flag).exists(),
            "the bogus flag is removed, not merely ignored"
        );

        // …but ordinary clock skew is NOT a bogus stamp: a stamp a few minutes
        // ahead (an NTP step that has not landed, an RTC read at boot) is still
        // an honest pause somebody issued.
        std::fs::write(&flag, "").expect("re-issue");
        age_file(&flag, -600);
        assert!(
            enforcement_paused(),
            "a stamp inside the future slack is clock skew, and the pause holds"
        );

        std::env::remove_var("CHARTER_PAUSE_FLAG");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 03-G5: the pure verdict behind the test above, including the boundaries
    /// the filesystem test cannot hit exactly.
    #[test]
    fn a_pause_lapses_when_it_is_too_old_or_stamped_in_the_future() {
        // In force.
        assert_eq!(pause_lapse(Some(0)), None);
        assert_eq!(pause_lapse(Some(PAUSE_MAX_SECS)), None);
        // Too old.
        assert_eq!(
            pause_lapse(Some(PAUSE_MAX_SECS + 1)),
            Some(PauseLapse::Expired)
        );
        // Future, within slack: clock skew, still in force.
        assert_eq!(pause_lapse(Some(-1)), None);
        assert_eq!(pause_lapse(Some(-PAUSE_FUTURE_SLACK_SECS)), None);
        // Future, beyond slack: a bogus stamp that could never age out.
        assert_eq!(
            pause_lapse(Some(-PAUSE_FUTURE_SLACK_SECS - 1)),
            Some(PauseLapse::FutureStamp)
        );
        // Unreadable mtime stays a LIVE pause — the fail direction that does
        // not re-freeze a machine somebody is repairing.
        assert_eq!(pause_lapse(None), None);
    }

    /// 02b-G3: an unloadable machine key degrades the run; it does not end it.
    /// `run()` used to `?` this straight out of the process, which
    /// `Restart=always` turned into a crash loop enforcing nothing at all —
    /// with `ExecStopPost=charter-recovery --thaw-all` thawing the box on every
    /// cycle. The key that WON'T load is exactly the loose-mode/foreign-owned
    /// case 02b-G3's own check added, so the check would have caused the
    /// bypass it was written to close.
    #[test]
    fn an_unloadable_machine_key_degrades_the_run_rather_than_ending_it() {
        let (secret, err) = machine_key_outcome(Ok([7u8; 32]));
        assert_eq!(secret, Some([7u8; 32]));
        assert!(err.is_none());

        let (secret, err) = machine_key_outcome(Err(charter_sys::SysError::Io(
            "refusing a world-readable key".into(),
        )));
        assert_eq!(secret, None, "no identity, so nothing that needs one runs");
        assert!(
            err.is_some_and(|e| e.contains("world-readable")),
            "and the reason reaches the journal rather than being swallowed"
        );
    }

    /// 03-G5: a paused device keeps publishing STATUS. The numbers freeze
    /// (no enforcement pass ran to produce new ones), `pausedByAdmin` is set,
    /// and `locked` goes false because `thaw_all` has just run — a guardian
    /// staring at a lock screen that is not there is the readout this fixes.
    #[test]
    fn a_paused_device_publishes_frozen_numbers_and_says_it_is_paused() {
        let mut last = charter_proto::StatusPayload::from_json(
            &crate::status_emit::build_status(
                charter_primitives::PubKey::from_hex(&"11".repeat(32)).expect("subject"),
                charter_primitives::PubKey::from_hex(&"22".repeat(32)).expect("machine"),
                1000,
                &charter_schedule::Remaining {
                    schedule_secs: 60,
                    budget_secs: 120,
                    effective_secs: 60,
                    extension_secs: 0,
                    locked: true,
                    reason: Some(charter_schedule::LockReason::Budget),
                    next_open_secs: None,
                    budget_day_secs: 120,
                    budget_week_secs: -1,
                },
                4242,
                None,
                "2026-09-22".into(),
                None,
                charter_spine::child_policy::PolicySource::Guardian,
            )
            .to_json(),
        )
        .expect("round trips");
        last.daily_minutes = Some(120);

        let cur = paused_status(&last, 2000);
        assert_eq!(cur.ts, 2000, "re-stamped, so the heartbeat still fires");
        assert_eq!(cur.paused_by_admin, Some(true));
        assert!(!cur.locked, "the pause thawed everything");
        assert_eq!(cur.lock_reason, None);
        // Frozen: every metered number is last tick's.
        assert_eq!(cur.used_today_secs, last.used_today_secs);
        assert_eq!(cur.quota_left_secs, last.quota_left_secs);
        assert_eq!(cur.effective_secs, last.effective_secs);
        assert_eq!(cur.daily_minutes, Some(120));
        // And it emits: `locked` changing is a displayable state change, so the
        // guardian hears about the pause at once rather than on a heartbeat.
        assert!(crate::status_emit::should_emit_status(
            Some(&last),
            &cur,
            STATUS_HEARTBEAT_SECS
        ));
    }

    // ---- 03-B6: a poisoned shared mutex must not take the daemon down ----

    /// The two shared mutexes in the loop used to be `.expect()`ed. A panic
    /// anywhere in the tick while `time_left_snapshots` was held poisoned the
    /// lock, after which `TimeLeft()` panicked inside the D-Bus handler too —
    /// so one input-dependent panic became a crash on every later read. This
    /// pins the recovery, which is the whole of the decision.
    #[test]
    fn a_poisoned_lock_is_recovered_rather_than_re_panicked() {
        use std::sync::{Arc, Mutex};
        let m: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(vec![1]));
        let m2 = Arc::clone(&m);
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("a probe blew up while holding the lock");
        })
        .join();
        assert!(m.lock().is_err(), "the lock really is poisoned");
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(*g, vec![1], "and the data behind it is intact");
        g.push(2);
    }
}

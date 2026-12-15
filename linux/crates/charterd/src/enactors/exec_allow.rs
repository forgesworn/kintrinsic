//! The `exec.allow` enactor + request builder. Authority is the **sha256** in
//! the signed grant — never a path. The enactor re-hashes the COPIED bytes
//! while relocating into the root-owned store (TOCTOU close), stores under the
//! sha256 filename, validates + desktop-escapes the display name (it never
//! reaches a path), trusts the hash in fapolicyd, and drops a launcher. The
//! consumed-id was already burned at verify; a transient enact failure may only
//! retry the in-memory verified grant.
//!
//! An approval is the asking ward's alone: stored under their uid, trusted at
//! that path, with a launcher only their menu shows. The ward is the uid the
//! request record holds as asking (the guard proved the path beneath that
//! caller's own home); only a record without one falls back to whose home
//! holds the bound path. Every enact, and the daemon's start, re-asserts the
//! store's modes.
//!
//! What the reqId binds is the guard's **resolved** path, and the enactor
//! re-opens it through the same `openat2` door the guard used
//! ([`crate::exec_guard::open_bound_candidate`]) rather than by name — on the
//! blocking pool, never on a tick worker. See that function for why: between
//! the request and the grant the ward owns every component of that path, and a
//! FIFO left at it would otherwise block the enforcer into its watchdog.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use charter_primitives::Sha256Hex;
use charter_proto::{ExecAllowParams, GrantParams, OpType};
use charter_sys::effects::{AdmitMeta, ApprovedExecStore, TrustDb};
use charter_sys::SysError;
use charter_verify::VerifiedGrant;

use crate::enactor::{EnactContext, EnactOutcome, Enactor};
use crate::error::EnactError;
use crate::exec_guard::{
    open_bound_candidate, validate_exec_candidate_open, ExecPathError, ProbeExec,
};

/// Derive a safe display name from a source path (file stem, sanitized).
pub fn sanitize_name_from_path(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.split('.').next().unwrap_or(file);
    let cleaned: String = stem
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "app".to_string()
    } else {
        cleaned.chars().take(128).collect()
    }
}

/// Enacts `exec.allow` behind the approved-exec store + trust DB.
///
/// The store is held behind an `Arc` purely so the admit — an open plus a
/// streamed copy of up to 512 MiB, all of it synchronous — can be handed to
/// `spawn_blocking` without borrowing `self` into a `'static` task.
pub struct ExecAllowEnactor<S: ApprovedExecStore, T: TrustDb> {
    store: Arc<S>,
    trust: T,
    /// Whose approval a bound source path is, for a record that does not say
    /// who asked.
    owner_of: OwnerOf,
}

/// Resolves the ward a bound source path belongs to.
pub type OwnerOf = Box<dyn Fn(&str) -> Option<u32> + Send + Sync>;

/// The account whose home directory holds `path`, from a passwd document:
/// exactly one non-root account with a real home must contain it, or no
/// one's approval can be told and `None` is returned.
pub fn ward_for_source(passwd: &str, path: &str) -> Option<u32> {
    let mut found = None;
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        let (Some(uid), Some(home)) = (f.get(2).and_then(|u| u.parse::<u32>().ok()), f.get(5))
        else {
            continue;
        };
        let home = home.trim_end_matches('/');
        if uid == 0 || home.is_empty() {
            continue;
        }
        let within = path
            .strip_prefix(home)
            .is_some_and(|rest| rest.starts_with('/'));
        if within {
            if found.is_some_and(|u| u != uid) {
                return None;
            }
            found = Some(uid);
        }
    }
    found
}

impl<S: ApprovedExecStore + 'static, T: TrustDb> ExecAllowEnactor<S, T> {
    /// The ward is read from `/etc/passwd` at each enact.
    pub fn new(store: S, trust: T) -> Self {
        Self::with_owner(
            store,
            trust,
            Box::new(|path| {
                let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
                ward_for_source(&passwd, path)
            }),
        )
    }
    pub fn with_owner(store: S, trust: T, owner_of: OwnerOf) -> Self {
        ExecAllowEnactor {
            store: Arc::new(store),
            trust,
            owner_of,
        }
    }
    pub fn store(&self) -> &S {
        &self.store
    }
    pub fn trust(&self) -> &T {
        &self.trust
    }
}

/// How a `SysError` out of the store maps onto the broker's retry policy.
/// `Conflict` (hash mismatch / bad name), `NotFound` and `Unsupported` (over
/// the ceiling, not a regular file) are all facts about the candidate that a
/// retry cannot change.
fn admit_error(e: SysError) -> EnactError {
    match e {
        SysError::Conflict(m) => EnactError::Terminal(m),
        SysError::NotFound => EnactError::Terminal("source missing".into()),
        SysError::Unsupported(m) => EnactError::Terminal(m),
        other => EnactError::Transient(other.to_string()),
    }
}

/// How the enact-time re-open's refusal reads to the ward. All terminal: the
/// bound path is no longer the file the guardian approved, and asking the same
/// grant again will not make it one. The ward can always re-request.
fn bound_open_error(e: ExecPathError) -> EnactError {
    EnactError::Terminal(match e {
        ExecPathError::SpecialFile => {
            "the approved file is no longer an ordinary file — ask again".into()
        }
        ExecPathError::OutsideManagedTree | ExecPathError::Traversal => {
            "the approved file is no longer where it was".into()
        }
        ExecPathError::NotReadableByCaller => "the approved file cannot be read".into(),
    })
}

#[async_trait]
impl<S: ApprovedExecStore + 'static, T: TrustDb> Enactor for ExecAllowEnactor<S, T> {
    fn op(&self) -> OpType {
        OpType::ExecAllow
    }

    async fn enact(
        &self,
        grant: &VerifiedGrant,
        ctx: &EnactContext,
    ) -> Result<EnactOutcome, EnactError> {
        let params = match grant.allow_params() {
            Some(GrantParams::ExecAllow(p)) => p,
            _ => return Err(EnactError::Terminal("not an exec.allow allow".into())),
        };
        let source_path = ctx
            .source_path
            .as_deref()
            .ok_or_else(|| EnactError::Terminal("no source path bound to reqId".into()))?;
        let sha = params.sha256.to_hex();
        // The ward is the one recorded as asking. A record from before that
        // was kept (or a root ask) falls back to whose home holds the path.
        let ward = match ctx.caller_uid {
            Some(uid) if uid != 0 => Some(uid),
            _ => (self.owner_of)(source_path),
        }
        .ok_or_else(|| EnactError::Terminal("cannot tell whose approval this is".into()))?;

        // An upgrade may have left older modes on the store.
        if let Err(e) = self.store.reassert().await {
            eprintln!("charterd: could not re-assert the approved store's modes: {e}");
        }

        // M8: resume-safe enact. Admit only if not already stored, then ALWAYS
        // (re)assert trust + launcher (both idempotent). The old code returned
        // Ok on `contains` BEFORE trusting, so a broker retry after a transient
        // trust failure short-circuited and left the binary stored-but-untrusted.
        let already = self
            .store
            .contains_for(ward, &sha)
            .await
            .map_err(|e| EnactError::Transient(e.to_string()))?;
        if !already {
            // Relocate + re-hash the COPIED bytes; mismatch / missing / bad-name /
            // noexec are TERMINAL (nothing stored on mismatch).
            let meta = AdmitMeta {
                name: params.name.clone(),
                size: params.size,
                origin: params.origin.clone(),
            };
            // The whole open-and-copy on the BLOCKING pool, never on an
            // executor worker. The copy is synchronous by construction (it
            // streams up to 512 MiB through sha256 into the store), and
            // `ctx.source_path` names a file inside the ward's own tree, on
            // whatever filesystem they put it on — an automounted or unplugged
            // one can stall the open for seconds whatever flags it carries.
            // A tick worker stalled there is the enforcer stalled: `WatchdogSec`
            // fires, and `ExecStopPost --thaw-all` unfreezes every managed
            // child. So it goes to a blocking thread, and this task awaits the
            // join handle instead of the syscall.
            let bound = source_path.to_string();
            let store = Arc::clone(&self.store);
            let sha_for_admit = sha.clone();
            let admitted = tokio::task::spawn_blocking(move || -> Result<(), EnactError> {
                // 03-B8 at ENACT time. The grant arrives long after the
                // request, and the ward owns every component of the bound path
                // in between. Re-open it through the SAME openat2 door the
                // request-time guard used — no symlink followed, no magic
                // link, `O_NOFOLLOW | O_NONBLOCK` so a FIFO cannot park us, and
                // an `fstat` on the descriptor that only a regular file
                // survives — and copy from THAT descriptor. The path-taking
                // `admit` is not used on this route at all.
                let file = open_bound_candidate(Path::new(&bound)).map_err(bound_open_error)?;
                // The store's admit is `async` by trait shape but does no IO
                // await; driving it here keeps the bytes on this thread.
                tokio::runtime::Handle::current()
                    .block_on(store.admit_for(ward, &file, &bound, &sha_for_admit, &meta))
                    .map_err(admit_error)
            })
            .await;
            match admitted {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                // A panicked or cancelled blocking task is an enact that did
                // not happen — reported as a failure the broker can retry,
                // never propagated as a panic that would take the tick with it.
                Err(join) => {
                    return Err(EnactError::Transient(format!("admit task failed: {join}")))
                }
            }
        }

        // Trust the hash. Failure is fail-CLOSED: the binary is stored but
        // UNTRUSTED, so it cannot execute. Transient (retry the in-memory grant);
        // on retry `already` is true so admit is skipped but trust still runs.
        self.trust
            .trust_path(&self.store.ward_bin_path(ward, &sha), &sha)
            .await
            .map_err(|e| EnactError::Transient(format!("trust failed: {e}")))?;

        // Drop the launcher (Name= is desktop-escaped; Exec= is the store path).
        self.store
            .launcher_for(ward, &sha, &params.name)
            .await
            .map_err(|e| EnactError::Transient(e.to_string()))?;

        Ok(EnactOutcome {
            detail: Some(if already { "re-asserted" } else { "approved" }.into()),
        })
    }
}

/// Withdraw one approval (`owner` `None`: a shared entry from before
/// per-ward storage): the copy, its launcher and its trust.
pub async fn withdraw_approval<S: ApprovedExecStore + ?Sized, T: TrustDb + ?Sized>(
    store: &S,
    trust: &T,
    owner: Option<u32>,
    sha256_hex: &str,
) -> Result<(), SysError> {
    let path = store.withdraw(owner, sha256_hex).await?;
    trust.untrust_path(&path).await
}

/// Withdraw every approval (the guardian released this device). Returns how
/// many were withdrawn; one that fails is logged and the rest go on.
pub async fn withdraw_all<S: ApprovedExecStore + ?Sized, T: TrustDb + ?Sized>(
    store: &S,
    trust: &T,
) -> usize {
    let Ok(all) = store.list_owned().await else {
        return 0;
    };
    let mut done = 0;
    for (owner, sha) in all {
        match withdraw_approval(store, trust, owner, &sha).await {
            Ok(()) => done += 1,
            Err(e) => eprintln!("charterd: could not withdraw approved program {sha}: {e}"),
        }
    }
    done
}

/// Why building an exec.allow request failed (no request is published).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecRequestError {
    /// The client sent no `{"path": ...}` to admit.
    MissingPath,
    /// The confused-deputy guard rejected the path.
    ConfusedDeputy(ExecPathError),
    /// The source could not be inspected.
    SourceMissing,
    /// The derived name was invalid (should not happen after sanitize).
    BadName,
    /// The inspected hash was malformed.
    BadHash,
}

impl std::fmt::Display for ExecRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecRequestError::MissingPath => write!(f, "no file path in the exec.allow request"),
            ExecRequestError::ConfusedDeputy(e) => {
                let why = match e {
                    ExecPathError::Traversal => "the path contains '..'",
                    ExecPathError::OutsideManagedTree => "the file is outside your home folder",
                    ExecPathError::NotReadableByCaller => "you don't have read access to that file",
                    ExecPathError::SpecialFile => "that isn't a regular file",
                };
                write!(f, "can't approve this file: {why}")
            }
            ExecRequestError::SourceMissing => write!(f, "the file could not be read"),
            ExecRequestError::BadName => write!(f, "invalid application name"),
            ExecRequestError::BadHash => write!(f, "the file could not be hashed"),
        }
    }
}

/// The resolved exec.allow request: the params + the reqId source-path binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub params: ExecAllowParams,
    /// The guard's **resolved** path — every symlink already followed, proven
    /// beneath the caller's managed root — never the raw string the ward sent.
    /// This is what the enactor re-opens, and only through
    /// [`crate::exec_guard::open_bound_candidate`].
    pub source_path: String,
}

/// Build an `exec.allow` request: confused-deputy guard, then inspect (hash +
/// size). The hash never leaves charterd in the surfaced metadata.
pub async fn build_exec_allow_request<S: ApprovedExecStore>(
    store: &S,
    source_path: &str,
    managed_root: &str,
    caller_uid: u32,
    probe: &dyn ProbeExec,
) -> Result<ExecRequest, ExecRequestError> {
    // 03-B8 (TOCTOU): the guard hands back the OPEN candidate, not a verdict on
    // a path. Inspecting from that descriptor is what binds the hash to the
    // file that passed the guard — an `inspect(source_path)` here would walk
    // the ward's own directory tree a second time, and they are free to have
    // re-pointed a component of it since.
    let validated = validate_exec_candidate_open(source_path, managed_root, caller_uid, probe)
        .map_err(ExecRequestError::ConfusedDeputy)?;
    // What gets BOUND to the reqId is the guard's RESOLVED path, not the string
    // the ward handed us. The raw name is a request about the tree as it was:
    // every component of it belongs to the ward, and between this request and
    // the grant that answers it they are free to re-point any of them. The
    // resolved path is the one the guard proved beneath the managed root, with
    // every symlink already followed once, under charterd's own eyes — and it
    // is the only path the enactor will consent to re-open (see
    // `exec_guard::open_bound_candidate`).
    let resolved = validated
        .resolved
        .to_str()
        .ok_or(ExecRequestError::SourceMissing)?
        .to_string();
    let inspect = store
        .inspect_from_file(&validated.file, &resolved)
        .await
        .map_err(|_| ExecRequestError::SourceMissing)?;
    // The display name still comes from what the ward asked for: it is a label,
    // never a path, and it is validated + desktop-escaped downstream.
    let name = sanitize_name_from_path(source_path);
    let sha256 = Sha256Hex::from_hex(&inspect.sha256).map_err(|_| ExecRequestError::BadHash)?;
    Ok(ExecRequest {
        params: ExecAllowParams {
            name,
            sha256,
            size: inspect.size,
            origin: None,
        },
        source_path: resolved,
    })
}

/// Resolve what the live `submit_request` must hand the broker for an
/// `exec.allow`: the SERVER-inspected [`ExecAllowParams`] (as JSON) and the real
/// `source_path` to bind to the reqId. `params` is the client's request body
/// (`{"path": ...}` from `charter run`); `caller_uid` is the KERNEL-attested uid
/// of the D-Bus caller (never taken from `params`) and `managed_root` is that
/// caller's own home — together they drive the confused-deputy guard.
///
/// This is the seam the live handler was missing: it used to publish the raw
/// `{"path": ...}` with `source_path = None`, so every real `exec.allow` enact
/// died with "no source path bound to reqId". Returning the bound path here — and
/// having the handler forward it as `Some(_)` — is what makes real grants enact.
/// The returned params carry NO raw path (only name + sha256 + size); the hash
/// authority never comes from the client.
pub async fn plan_exec_allow<S: ApprovedExecStore>(
    params: &serde_json::Value,
    caller_uid: u32,
    store: &S,
    managed_root: &str,
    probe: &dyn ProbeExec,
) -> Result<(serde_json::Value, String), ExecRequestError> {
    let candidate = params
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or(ExecRequestError::MissingPath)?;
    let req = build_exec_allow_request(store, candidate, managed_root, caller_uid, probe).await?;
    let params = serde_json::to_value(&req.params).map_err(|_| ExecRequestError::BadHash)?;
    Ok((params, req.source_path))
}

/// Outstanding requests a caller may have before an `exec.allow` is refused
/// without hashing anything: the broker's own per-caller cap, checked first
/// so a flood is turned away before it costs a read of the file.
pub const EXEC_PRECHECK_MAX_PENDING: usize = 8;

/// Whether a caller with `outstanding` unanswered requests is refused up
/// front.
pub fn too_many_pending(outstanding: usize) -> bool {
    outstanding >= EXEC_PRECHECK_MAX_PENDING
}

/// One `exec.allow` inspection per caller uid at a time: hashing reads up to
/// the whole file, so concurrent calls from one ward must not multiply it.
#[derive(Default, Clone)]
pub struct InspectGate {
    busy: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
}

/// Held while a caller's inspection runs; frees the slot on drop.
pub struct InspectPass {
    busy: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
    uid: u32,
}

impl InspectGate {
    /// The caller's slot, or `None` if one of their inspections is running.
    pub fn try_enter(&self, uid: u32) -> Option<InspectPass> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        busy.insert(uid).then(|| InspectPass {
            busy: std::sync::Arc::clone(&self.busy),
            uid,
        })
    }
}

impl Drop for InspectPass {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.uid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ward_is_the_one_whose_home_holds_the_path() {
        let passwd = "root:x:0:0::/root:/bin/bash\n\
                      kid:x:1001:1001::/srv/wards/kid:/bin/bash\n\
                      kidder:x:1002:1002::/srv/wards/kidder/:/bin/bash\n\
                      svc:x:999:999::/:/usr/sbin/nologin\n";
        assert_eq!(
            ward_for_source(passwd, "/srv/wards/kid/Game.AppImage"),
            Some(1001)
        );
        assert_eq!(ward_for_source(passwd, "/srv/wards/kidder/a/b"), Some(1002));
        assert_eq!(ward_for_source(passwd, "/root/x"), None);
        assert_eq!(ward_for_source(passwd, "/tmp/x"), None);
        // Two accounts sharing a home: nobody's approval can be told.
        let shared = "a:x:1001:1001::/srv/wards/a:/bin/sh\nb:x:1003:1003::/srv/wards/a:/bin/sh\n";
        assert_eq!(ward_for_source(shared, "/srv/wards/a/x"), None);
    }

    #[test]
    fn one_inspection_per_caller_at_a_time() {
        let gate = InspectGate::default();
        let pass = gate.try_enter(1001).expect("first is let in");
        assert!(gate.try_enter(1001).is_none(), "a second waits its turn");
        assert!(
            gate.try_enter(1002).is_some(),
            "another caller is not held up"
        );
        drop(pass);
        assert!(gate.try_enter(1001).is_some(), "freed on drop");
    }

    #[test]
    fn a_caller_at_the_pending_cap_is_refused_before_hashing() {
        assert!(!too_many_pending(EXEC_PRECHECK_MAX_PENDING - 1));
        assert!(too_many_pending(EXEC_PRECHECK_MAX_PENDING));
    }

    #[test]
    fn name_from_path_is_sanitized() {
        assert_eq!(
            sanitize_name_from_path("/home/managed/SuperTuxKart.AppImage"),
            "SuperTuxKart"
        );
        assert_eq!(sanitize_name_from_path("/home/managed/.hidden"), "app"); // empty stem -> fallback
        assert_eq!(sanitize_name_from_path("/x/wei;rd|name.bin"), "weirdname");
    }
}

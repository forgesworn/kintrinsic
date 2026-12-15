//! IO effect ports. Every trait has a deterministic in-memory `Mock*` (all
//! headless tests) and a `Real*` impl. The `Real*` impls' pure cores
//! (path/argv construction, `/proc` + db parsing, the VT-lock mapping) run +
//! are tested on the headless gate; the OS-touching tail (shell-outs, sysfs/
//! ioctl writes, the lock spawn) is compile-verified here and exercised on the
//! Mint VM.

use async_trait::async_trait;

use crate::error::SysResult;

/// App metadata surfaced to the guardian at approval time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatpakAppInfo {
    pub reference: String,
    pub name: String,
    /// The app's requested permissions/portals (advisory, for the guardian).
    pub permissions: Vec<String>,
}

/// Flatpak system install/query (Phase 4). The real impl shells out with
/// args-arrays only (never a shell) and applies charterd-tightened overrides.
#[async_trait]
pub trait FlatpakOps: Send + Sync {
    /// Resolve a Flathub reference to its display metadata + permissions.
    async fn resolve(&self, reference: &str) -> SysResult<FlatpakAppInfo>;
    /// Whether `reference` is already installed system-wide.
    async fn is_installed_system(&self, reference: &str) -> SysResult<bool>;
    /// System-install `reference` (idempotent at the caller; tightened
    /// overrides applied in the real impl).
    async fn install_system(&self, reference: &str) -> SysResult<()>;
    /// The app's requested permissions/portals.
    async fn app_permissions(&self, reference: &str) -> SysResult<Vec<String>>;
}

/// Share a `FlatpakOps` behind an `Arc` (the enactor owns one; tests keep a
/// clone to inspect call records).
#[async_trait]
impl<T: FlatpakOps + ?Sized> FlatpakOps for std::sync::Arc<T> {
    async fn resolve(&self, reference: &str) -> SysResult<FlatpakAppInfo> {
        (**self).resolve(reference).await
    }
    async fn is_installed_system(&self, reference: &str) -> SysResult<bool> {
        (**self).is_installed_system(reference).await
    }
    async fn install_system(&self, reference: &str) -> SysResult<()> {
        (**self).install_system(reference).await
    }
    async fn app_permissions(&self, reference: &str) -> SysResult<Vec<String>> {
        (**self).app_permissions(reference).await
    }
}

/// fapolicyd trust-DB append/reload (Phase 5 finalizes).
#[async_trait]
pub trait TrustDb: Send + Sync {
    /// Trust an executable by its sha256 hex.
    async fn trust_hash(&self, sha256_hex: &str) -> SysResult<()>;
    /// Trust the executable stored at `path` (a ward's own copy of
    /// `sha256_hex`). Defaults to [`trust_hash`](Self::trust_hash).
    async fn trust_path(&self, path: &str, sha256_hex: &str) -> SysResult<()> {
        let _ = path;
        self.trust_hash(sha256_hex).await
    }
    /// Withdraw the trust given to `path`. Defaults to nothing to withdraw.
    async fn untrust_path(&self, path: &str) -> SysResult<()> {
        let _ = path;
        Ok(())
    }
}

/// Share a `TrustDb` behind an `Arc`.
#[async_trait]
impl<T: TrustDb + ?Sized> TrustDb for std::sync::Arc<T> {
    async fn trust_hash(&self, sha256_hex: &str) -> SysResult<()> {
        (**self).trust_hash(sha256_hex).await
    }
    async fn trust_path(&self, path: &str, sha256_hex: &str) -> SysResult<()> {
        (**self).trust_path(path, sha256_hex).await
    }
    async fn untrust_path(&self, path: &str) -> SysResult<()> {
        (**self).untrust_path(path).await
    }
}

/// Display metadata for an admitted binary. The `name` is validated and only
/// ever used as a desktop-entry-escaped `Name=` — it NEVER reaches a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmitMeta {
    pub name: String,
    pub size: u64,
    pub origin: Option<String>,
}

/// The result of inspecting a source binary (for building the request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectResult {
    pub sha256: String,
    pub size: u64,
}

/// Why a display name was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameError;

/// Validate an exec display name: non-empty, length-bounded, no `/`, `..`, NUL,
/// or control characters. (Stops path traversal + desktop-entry injection.)
pub fn validate_display_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() || name.len() > 128 {
        return Err(NameError);
    }
    if name.contains('/') || name.contains("..") {
        return Err(NameError);
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(NameError);
    }
    Ok(())
}

/// Escape a (already-validated) name for a desktop-entry `Name=` value.
pub fn desktop_escape(name: &str) -> String {
    // Backslash escaping; control chars (incl. CR/LF) are already rejected by
    // validate_display_name, stripped here as belt-and-suspenders.
    name.replace('\\', "\\\\").replace(['\r', '\n'], "")
}

/// The root-owned approved-exec store. `admit` re-hashes the COPIED bytes (TOCTOU
/// close) and stores under the sha256 filename — never `meta.name`.
#[async_trait]
pub trait ApprovedExecStore: Send + Sync {
    /// Hash + size a source binary (request-building side).
    async fn inspect(&self, src_path: &str) -> SysResult<InspectResult>;
    /// Hash + size a source binary the caller has **already opened**.
    ///
    /// 03-B8 (TOCTOU): the confused-deputy guard validates a candidate and
    /// opens it in one breath, under `openat2(RESOLVE_BENEATH)`. Handing that
    /// same descriptor here is what makes the check binding — a second
    /// open-by-path would re-walk a tree the ward can rewrite in between, and
    /// the bytes hashed could be from a different file than the one that
    /// passed. `src_path` is context for errors only; the fd is the identity.
    ///
    /// The default delegates to [`inspect`](Self::inspect), so a store with no
    /// fd-aware path (the mocks) keeps working unchanged.
    async fn inspect_from_file(
        &self,
        src: &std::fs::File,
        src_path: &str,
    ) -> SysResult<InspectResult> {
        let _ = src;
        self.inspect(src_path).await
    }
    /// Whether the store already holds a binary with this sha256 hex.
    async fn contains(&self, sha256_hex: &str) -> SysResult<bool>;
    /// Copy `src_path` into the store, re-hashing the copied bytes; on mismatch
    /// with `expected_sha256` nothing is stored (`Conflict`). Stores under the
    /// sha256 filename; `meta.name` is validated and never used as a path.
    async fn admit(&self, src_path: &str, expected_sha256: &str, meta: &AdmitMeta)
        -> SysResult<()>;
    /// [`admit`](Self::admit) reading from an **already-open** descriptor
    /// rather than re-opening `src_path`. Same guarantees otherwise: the copy
    /// is re-hashed as it lands and nothing is stored on mismatch. Default
    /// delegates to [`admit`](Self::admit).
    async fn admit_from_file(
        &self,
        src: &std::fs::File,
        src_path: &str,
        expected_sha256: &str,
        meta: &AdmitMeta,
    ) -> SysResult<()> {
        let _ = src;
        self.admit(src_path, expected_sha256, meta).await
    }
    /// Write a launcher `.desktop` whose `Exec=` points at the stored sha256
    /// path and whose `Name=` is the desktop-escaped display name.
    async fn launcher(&self, sha256_hex: &str, name: &str) -> SysResult<()>;
    /// List stored sha256 hexes.
    async fn list(&self) -> SysResult<Vec<String>>;
    /// Remove a stored binary + its launcher.
    async fn remove(&self, sha256_hex: &str) -> SysResult<()>;

    // ---- per-ward storage. An approval serves only the ward it was granted
    // to; `None` as an owner is a shared entry from before approvals were
    // kept per ward. The defaults fall back to the shared store, for a store
    // with no notion of wards (the mocks of other platforms).

    /// Where `uid`'s copy of `sha256_hex` is kept: the path that is trusted.
    fn ward_bin_path(&self, uid: u32, sha256_hex: &str) -> String {
        format!("/var/lib/charter/approved/{uid}/{sha256_hex}/run")
    }
    /// Whether `uid`'s store already holds `sha256_hex`.
    async fn contains_for(&self, uid: u32, sha256_hex: &str) -> SysResult<bool> {
        let _ = uid;
        self.contains(sha256_hex).await
    }
    /// [`admit_from_file`](Self::admit_from_file) into `uid`'s own store.
    async fn admit_for(
        &self,
        uid: u32,
        src: &std::fs::File,
        src_path: &str,
        expected_sha256: &str,
        meta: &AdmitMeta,
    ) -> SysResult<()> {
        let _ = uid;
        self.admit_from_file(src, src_path, expected_sha256, meta)
            .await
    }
    /// A launcher for `uid`'s copy, shown to that ward only.
    async fn launcher_for(&self, uid: u32, sha256_hex: &str, name: &str) -> SysResult<()> {
        let _ = uid;
        self.launcher(sha256_hex, name).await
    }
    /// Re-apply the store's modes (an upgrade may find older ones). Returns
    /// the shared entries from before per-ward storage, left where they are.
    async fn reassert(&self) -> SysResult<Vec<String>> {
        Ok(Vec::new())
    }
    /// Every stored program with its owner.
    async fn list_owned(&self) -> SysResult<Vec<(Option<u32>, String)>> {
        Ok(self.list().await?.into_iter().map(|h| (None, h)).collect())
    }
    /// Remove one program and its launcher. Returns the binary's path, whose
    /// trust is then withdrawn.
    async fn withdraw(&self, owner: Option<u32>, sha256_hex: &str) -> SysResult<String> {
        self.remove(sha256_hex).await?;
        Ok(match owner {
            Some(uid) => self.ward_bin_path(uid, sha256_hex),
            None => format!("/var/lib/charter/approved/{sha256_hex}/run"),
        })
    }
}

/// Share an `ApprovedExecStore` behind an `Arc`.
#[async_trait]
impl<S: ApprovedExecStore + ?Sized> ApprovedExecStore for std::sync::Arc<S> {
    async fn inspect(&self, src_path: &str) -> SysResult<InspectResult> {
        (**self).inspect(src_path).await
    }
    async fn inspect_from_file(
        &self,
        src: &std::fs::File,
        src_path: &str,
    ) -> SysResult<InspectResult> {
        // Forwarded explicitly: taking the trait DEFAULT here would quietly
        // drop the descriptor and send an `Arc<RealApprovedExecStore>` back
        // down the open-by-path route the fd exists to avoid.
        (**self).inspect_from_file(src, src_path).await
    }
    async fn contains(&self, sha256_hex: &str) -> SysResult<bool> {
        (**self).contains(sha256_hex).await
    }
    async fn admit(&self, src: &str, expected: &str, meta: &AdmitMeta) -> SysResult<()> {
        (**self).admit(src, expected, meta).await
    }
    async fn admit_from_file(
        &self,
        src: &std::fs::File,
        src_path: &str,
        expected: &str,
        meta: &AdmitMeta,
    ) -> SysResult<()> {
        (**self)
            .admit_from_file(src, src_path, expected, meta)
            .await
    }
    async fn launcher(&self, sha256_hex: &str, name: &str) -> SysResult<()> {
        (**self).launcher(sha256_hex, name).await
    }
    async fn list(&self) -> SysResult<Vec<String>> {
        (**self).list().await
    }
    async fn remove(&self, sha256_hex: &str) -> SysResult<()> {
        (**self).remove(sha256_hex).await
    }
    fn ward_bin_path(&self, uid: u32, sha256_hex: &str) -> String {
        (**self).ward_bin_path(uid, sha256_hex)
    }
    async fn contains_for(&self, uid: u32, sha256_hex: &str) -> SysResult<bool> {
        (**self).contains_for(uid, sha256_hex).await
    }
    async fn admit_for(
        &self,
        uid: u32,
        src: &std::fs::File,
        src_path: &str,
        expected: &str,
        meta: &AdmitMeta,
    ) -> SysResult<()> {
        (**self).admit_for(uid, src, src_path, expected, meta).await
    }
    async fn launcher_for(&self, uid: u32, sha256_hex: &str, name: &str) -> SysResult<()> {
        (**self).launcher_for(uid, sha256_hex, name).await
    }
    async fn reassert(&self) -> SysResult<Vec<String>> {
        (**self).reassert().await
    }
    async fn list_owned(&self) -> SysResult<Vec<(Option<u32>, String)>> {
        (**self).list_owned().await
    }
    async fn withdraw(&self, owner: Option<u32>, sha256_hex: &str) -> SysResult<String> {
        (**self).withdraw(owner, sha256_hex).await
    }
}

/// Execution-gate query (Phase 5 finalizes).
#[async_trait]
pub trait ExecGate: Send + Sync {
    /// Whether `path` is currently blocked from execution.
    async fn is_blocked(&self, path: &str) -> SysResult<bool>;
}

/// fapolicyd denial watch (Phase 5 finalizes) — surfaces blocked execs as
/// prompts instead of silent failures.
#[async_trait]
pub trait DenialWatch: Send + Sync {
    /// The next observed denial path, if any.
    async fn next_denial(&self) -> SysResult<Option<String>>;
}

/// cgroup-v2 app-slice freeze/thaw (Phase 6 finalizes). The freeze target is
/// always the managed `app.slice` — never `charterd` or the lock UI.
#[async_trait]
pub trait CgroupFreezer: Send + Sync {
    /// Freeze the named target.
    async fn freeze(&self, target: &str) -> SysResult<()>;
    /// Thaw the named target.
    async fn thaw(&self, target: &str) -> SysResult<()>;
    /// True iff the target cgroup slice exists (i.e. the user has a live session,
    /// so there is something to freeze). The enforcement loop reconciles the
    /// freeze state level-triggered, so it must not attempt — and error on — a
    /// slice that does not exist yet (a managed child who is not logged in).
    async fn exists(&self, target: &str) -> bool;
}

/// Session control: show/hide the undismissable Charter lock (Phase 6).
#[async_trait]
pub trait SessionControl: Send + Sync {
    /// Show the fullscreen lock (acquire grab) before freezing, with a `title`
    /// + `detail` message explaining why (so the child sees "Time's up for
    /// today", not a blank screen).
    async fn show_lock(&self, title: &str, detail: &str) -> SysResult<()>;
    /// Hide the lock on thaw.
    async fn hide_lock(&self) -> SysResult<()>;
}

/// Virtual-terminal switching control (Phase 6).
#[async_trait]
pub trait VtControl: Send + Sync {
    /// Enable/disable VT switching for the managed session.
    async fn set_vt_switching(&self, enabled: bool) -> SysResult<()>;
    /// Switch the console to `vt` (VT_ACTIVATE) — un-strands a display parked
    /// on a dead VT after the locked session ends. Requires switching enabled.
    async fn activate_vt(&self, vt: u32) -> SysResult<()>;
}

/// Mount options inspection (Phase 9).
#[async_trait]
pub trait MountOps: Send + Sync {
    /// The mount options currently in effect for `target`.
    async fn read_options(&self, target: &str) -> SysResult<Vec<String>>;
}

/// polkit rule presence (Phase 9).
#[async_trait]
pub trait PolkitOps: Send + Sync {
    /// Whether the Charter polkit rules are installed.
    async fn rules_present(&self) -> SysResult<bool>;
}

/// Account administration (Phase 9). The DOB clear-path lives in the
/// `charter-setup` crate, the single module allowlisted by the privacy guard —
/// no `birthDate` token appears here.
#[async_trait]
pub trait AccountOps: Send + Sync {
    /// Whether `user` is a member of an admin group (sudo/adm/lpadmin).
    async fn in_admin_group(&self, user: &str) -> SysResult<bool>;
}

/// systemctl unit control (Phase 9).
#[async_trait]
pub trait SystemctlOps: Send + Sync {
    /// Whether `unit` is active.
    async fn is_active(&self, unit: &str) -> SysResult<bool>;
}

/// Firefox machine-policy file management (web content control). The real impl
/// writes the rendered `policies.json` root-owned + immutable and re-asserts on
/// drift. `policies_json` is the opaque rendered document (see `charter-webpolicy`).
#[async_trait]
pub trait WebPolicyOps: Send + Sync {
    /// Install/refresh the Firefox policy document (idempotent state-sync).
    async fn write_policies(&self, policies_json: &str) -> SysResult<()>;
    /// Remove the managed policy file (content control revoked).
    async fn clear_policies(&self) -> SysResult<()>;
}

/// DNS-layer filtering management (web content control): configure the local
/// resolver (AdGuard Home), pin `/etc/resolv.conf`, firewall DNS/QUIC. The real
/// impl interprets `plan_json` (the opaque rendered DNS plan).
#[async_trait]
pub trait DnsFilterOps: Send + Sync {
    /// Apply the DNS filtering plan + pin the resolver (idempotent state-sync).
    async fn apply_plan(&self, plan_json: &str) -> SysResult<()>;
    /// Tear down filtering + unpin the resolver (content control revoked).
    async fn clear(&self) -> SysResult<()>;
}

// ---------------------------------------------------------------------------
// Mock impls.
// ---------------------------------------------------------------------------

#[cfg(feature = "mock")]
mod mock {
    use std::sync::Mutex;

    use super::*;

    /// Mock flatpak: a seeded catalog, an installed set, an install-call
    /// recorder, and an offline toggle.
    #[derive(Default)]
    pub struct MockFlatpakOps {
        catalog: Mutex<Vec<FlatpakAppInfo>>,
        installed: Mutex<Vec<String>>,
        install_calls: Mutex<Vec<String>>,
        offline: Mutex<bool>,
    }
    impl MockFlatpakOps {
        pub fn new() -> Self {
            Self::default()
        }
        /// Add a resolvable app to the catalog.
        pub fn with_app(self, reference: &str, name: &str, permissions: &[&str]) -> Self {
            self.catalog.lock().expect("lock").push(FlatpakAppInfo {
                reference: reference.to_string(),
                name: name.to_string(),
                permissions: permissions.iter().map(|s| s.to_string()).collect(),
            });
            self
        }
        /// Seed an already-installed reference.
        pub fn with_installed(self, reference: &str) -> Self {
            self.installed
                .lock()
                .expect("lock")
                .push(reference.to_string());
            self
        }
        /// Force the offline state (resolve/install fail).
        pub fn set_offline(&self, offline: bool) {
            *self.offline.lock().expect("lock") = offline;
        }
        /// The references passed to `install_system`, in order.
        pub fn install_calls(&self) -> Vec<String> {
            self.install_calls.lock().expect("lock").clone()
        }
        fn lookup(&self, reference: &str) -> Option<FlatpakAppInfo> {
            self.catalog
                .lock()
                .expect("lock")
                .iter()
                .find(|a| a.reference == reference)
                .cloned()
        }
    }
    #[async_trait]
    impl FlatpakOps for MockFlatpakOps {
        async fn resolve(&self, reference: &str) -> SysResult<FlatpakAppInfo> {
            if *self.offline.lock().expect("lock") {
                return Err(crate::error::SysError::Io("offline".into()));
            }
            self.lookup(reference)
                .ok_or(crate::error::SysError::NotFound)
        }
        async fn is_installed_system(&self, reference: &str) -> SysResult<bool> {
            Ok(self
                .installed
                .lock()
                .expect("lock")
                .iter()
                .any(|r| r == reference))
        }
        async fn install_system(&self, reference: &str) -> SysResult<()> {
            if *self.offline.lock().expect("lock") {
                return Err(crate::error::SysError::Io("offline".into()));
            }
            self.install_calls
                .lock()
                .expect("lock")
                .push(reference.to_string());
            self.installed
                .lock()
                .expect("lock")
                .push(reference.to_string());
            Ok(())
        }
        async fn app_permissions(&self, reference: &str) -> SysResult<Vec<String>> {
            Ok(self
                .lookup(reference)
                .map(|a| a.permissions)
                .unwrap_or_default())
        }
    }

    /// Mock trust DB recording trusted hashes, with a failure injector.
    #[derive(Default)]
    pub struct MockTrustDb {
        trusted: Mutex<Vec<String>>,
        paths: Mutex<Vec<String>>,
        fail: Mutex<bool>,
        fail_times: Mutex<usize>,
    }
    impl MockTrustDb {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn trusted(&self) -> Vec<String> {
            self.trusted.lock().expect("lock").clone()
        }
        /// The paths trusted through `trust_path` and not withdrawn.
        pub fn trusted_paths(&self) -> Vec<String> {
            self.paths.lock().expect("lock").clone()
        }
        /// Make the next (and all) `trust_hash` calls fail (fail-closed test).
        pub fn set_fail(&self, fail: bool) {
            *self.fail.lock().expect("lock") = fail;
        }
        /// Fail the next `n` `trust_hash` calls, then succeed — exercises the
        /// broker's transient-retry loop (M8).
        pub fn set_fail_times(&self, n: usize) {
            *self.fail_times.lock().expect("lock") = n;
        }
    }
    #[async_trait]
    impl TrustDb for MockTrustDb {
        async fn trust_hash(&self, sha256_hex: &str) -> SysResult<()> {
            if *self.fail.lock().expect("lock") {
                return Err(crate::error::SysError::Io("fapolicyd reload failed".into()));
            }
            {
                let mut ft = self.fail_times.lock().expect("lock");
                if *ft > 0 {
                    *ft -= 1;
                    return Err(crate::error::SysError::Io(
                        "fapolicyd reload (transient)".into(),
                    ));
                }
            }
            self.trusted
                .lock()
                .expect("lock")
                .push(sha256_hex.to_string());
            Ok(())
        }
        async fn trust_path(&self, path: &str, sha256_hex: &str) -> SysResult<()> {
            self.trust_hash(sha256_hex).await?;
            let mut paths = self.paths.lock().expect("lock");
            if !paths.iter().any(|p| p == path) {
                paths.push(path.to_string());
            }
            Ok(())
        }
        async fn untrust_path(&self, path: &str) -> SysResult<()> {
            self.paths.lock().expect("lock").retain(|p| p != path);
            Ok(())
        }
    }

    /// Mock approved-exec store: an in-memory source fs + store + launchers, a
    /// `noexec` toggle, and `mutate_source` to exercise the TOCTOU close.
    #[derive(Default)]
    pub struct MockApprovedExecStore {
        source_fs: Mutex<Vec<(String, Vec<u8>)>>,
        store: Mutex<Vec<String>>,                       // sha256 hexes
        launchers: Mutex<Vec<(String, String, String)>>, // (sha256, name, desktop)
        noexec: Mutex<bool>,
        owned: Mutex<Vec<(Option<u32>, String)>>, // (owner, sha256)
        reasserted: Mutex<usize>,
    }
    impl MockApprovedExecStore {
        pub fn new() -> Self {
            Self::default()
        }
        /// Place a source binary at `path`.
        pub fn put_source(&self, path: &str, bytes: &[u8]) {
            let mut fs = self.source_fs.lock().expect("lock");
            fs.retain(|(p, _)| p != path);
            fs.push((path.to_string(), bytes.to_vec()));
        }
        /// Mutate a source binary after inspection (TOCTOU attempt).
        pub fn mutate_source(&self, path: &str, bytes: &[u8]) {
            self.put_source(path, bytes);
        }
        /// Mark the store root as a noexec mount (admit must refuse).
        pub fn set_noexec(&self, noexec: bool) {
            *self.noexec.lock().expect("lock") = noexec;
        }
        fn read_source(&self, path: &str) -> Option<Vec<u8>> {
            self.source_fs
                .lock()
                .expect("lock")
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, b)| b.clone())
        }
        /// The launcher desktop entries written, as `(sha256, name, desktop)`.
        pub fn launchers(&self) -> Vec<(String, String, String)> {
            self.launchers.lock().expect("lock").clone()
        }
        /// Every stored program with its owner.
        pub fn owned(&self) -> Vec<(Option<u32>, String)> {
            self.owned.lock().expect("lock").clone()
        }
        /// Place a shared entry from before per-ward storage.
        pub fn put_shared(&self, sha256_hex: &str) {
            self.store
                .lock()
                .expect("lock")
                .push(sha256_hex.to_string());
            self.owned
                .lock()
                .expect("lock")
                .push((None, sha256_hex.to_string()));
        }
        /// How many times the modes were re-asserted.
        pub fn reasserted(&self) -> usize {
            *self.reasserted.lock().expect("lock")
        }
    }
    #[async_trait]
    impl ApprovedExecStore for MockApprovedExecStore {
        async fn inspect(&self, src_path: &str) -> SysResult<InspectResult> {
            let bytes = self
                .read_source(src_path)
                .ok_or(crate::error::SysError::NotFound)?;
            Ok(InspectResult {
                sha256: hex32(&charter_crypto::sha256(&bytes)),
                size: bytes.len() as u64,
            })
        }
        async fn contains(&self, sha256_hex: &str) -> SysResult<bool> {
            Ok(self
                .store
                .lock()
                .expect("lock")
                .iter()
                .any(|h| h == sha256_hex))
        }
        async fn admit(
            &self,
            src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            // Validate the display name before it can reach a launcher.
            validate_display_name(&meta.name)
                .map_err(|_| crate::error::SysError::Conflict("invalid display name".into()))?;
            if *self.noexec.lock().expect("lock") {
                return Err(crate::error::SysError::Unsupported("NotOnExecMount".into()));
            }
            // Copy the bytes NOW and re-hash them (TOCTOU close).
            let bytes = self
                .read_source(src_path)
                .ok_or(crate::error::SysError::NotFound)?;
            let actual = hex32(&charter_crypto::sha256(&bytes));
            if actual != expected_sha256 {
                // Nothing is stored on mismatch.
                return Err(crate::error::SysError::Conflict("hash mismatch".into()));
            }
            self.store.lock().expect("lock").push(actual.clone());
            self.owned.lock().expect("lock").push((None, actual));
            Ok(())
        }
        async fn contains_for(&self, uid: u32, sha256_hex: &str) -> SysResult<bool> {
            Ok(self
                .owned
                .lock()
                .expect("lock")
                .iter()
                .any(|(o, h)| *o == Some(uid) && h == sha256_hex))
        }
        async fn admit_for(
            &self,
            uid: u32,
            src: &std::fs::File,
            src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            self.admit_from_file(src, src_path, expected_sha256, meta)
                .await?;
            let mut owned = self.owned.lock().expect("lock");
            // `admit` recorded it as shared: it is this ward's.
            if let Some(e) = owned
                .iter_mut()
                .rev()
                .find(|(o, h)| o.is_none() && h == expected_sha256)
            {
                e.0 = Some(uid);
            }
            Ok(())
        }
        async fn launcher_for(&self, uid: u32, sha256_hex: &str, name: &str) -> SysResult<()> {
            let escaped = desktop_escape(name);
            let path = self.ward_bin_path(uid, sha256_hex);
            let desktop = format!(
                "[Desktop Entry]\nType=Application\nName={escaped}\nExec={path}\nTryExec={path}\n"
            );
            self.launchers
                .lock()
                .expect("lock")
                .push((sha256_hex.to_string(), escaped, desktop));
            Ok(())
        }
        async fn reassert(&self) -> SysResult<Vec<String>> {
            *self.reasserted.lock().expect("lock") += 1;
            Ok(self
                .owned
                .lock()
                .expect("lock")
                .iter()
                .filter(|(o, _)| o.is_none())
                .map(|(_, h)| h.clone())
                .collect())
        }
        async fn list_owned(&self) -> SysResult<Vec<(Option<u32>, String)>> {
            Ok(self.owned())
        }
        async fn withdraw(&self, owner: Option<u32>, sha256_hex: &str) -> SysResult<String> {
            let mut owned = self.owned.lock().expect("lock");
            owned.retain(|(o, h)| !(*o == owner && h == sha256_hex));
            if !owned.iter().any(|(_, h)| h == sha256_hex) {
                self.store.lock().expect("lock").retain(|h| h != sha256_hex);
            }
            Ok(match owner {
                Some(uid) => self.ward_bin_path(uid, sha256_hex),
                None => format!("/var/lib/charter/approved/{sha256_hex}/run"),
            })
        }
        async fn launcher(&self, sha256_hex: &str, name: &str) -> SysResult<()> {
            let escaped = desktop_escape(name);
            let desktop = format!(
                "[Desktop Entry]\nType=Application\nName={escaped}\nExec=/var/lib/charter/approved/{sha256_hex}/run\n"
            );
            self.launchers
                .lock()
                .expect("lock")
                .push((sha256_hex.to_string(), escaped, desktop));
            Ok(())
        }
        async fn list(&self) -> SysResult<Vec<String>> {
            Ok(self.store.lock().expect("lock").clone())
        }
        async fn remove(&self, sha256_hex: &str) -> SysResult<()> {
            self.store.lock().expect("lock").retain(|h| h != sha256_hex);
            self.owned
                .lock()
                .expect("lock")
                .retain(|(_, h)| h != sha256_hex);
            self.launchers
                .lock()
                .expect("lock")
                .retain(|(h, _, _)| h != sha256_hex);
            Ok(())
        }
    }

    fn hex32(bytes: &[u8; 32]) -> String {
        let mut s = String::with_capacity(64);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    /// Mock exec gate.
    #[derive(Default)]
    pub struct MockExecGate;
    #[async_trait]
    impl ExecGate for MockExecGate {
        async fn is_blocked(&self, _path: &str) -> SysResult<bool> {
            Ok(true)
        }
    }

    /// Mock denial watch (always quiet).
    #[derive(Default)]
    pub struct MockDenialWatch;
    #[async_trait]
    impl DenialWatch for MockDenialWatch {
        async fn next_denial(&self) -> SysResult<Option<String>> {
            Ok(None)
        }
    }

    /// Mock cgroup freezer recording freeze/thaw calls.
    #[derive(Default)]
    pub struct MockCgroupFreezer {
        log: Mutex<Vec<(String, bool)>>, // (target, frozen)
    }
    impl MockCgroupFreezer {
        pub fn new() -> Self {
            Self::default()
        }
        /// True if `target` is currently frozen.
        pub fn is_frozen(&self, target: &str) -> bool {
            self.log
                .lock()
                .expect("lock")
                .iter()
                .rfind(|(t, _)| t == target)
                .map(|(_, f)| *f)
                .unwrap_or(false)
        }
    }
    #[async_trait]
    impl CgroupFreezer for MockCgroupFreezer {
        async fn freeze(&self, target: &str) -> SysResult<()> {
            self.log
                .lock()
                .expect("lock")
                .push((target.to_string(), true));
            Ok(())
        }
        async fn thaw(&self, target: &str) -> SysResult<()> {
            self.log
                .lock()
                .expect("lock")
                .push((target.to_string(), false));
            Ok(())
        }
        async fn exists(&self, _target: &str) -> bool {
            // The mock assumes a live session (there is always something to
            // freeze); tests that need to simulate a not-logged-in child use the
            // real freezer with a redirected root.
            true
        }
    }

    /// Mock session control recording lock visibility.
    #[derive(Default)]
    pub struct MockSessionControl {
        locked: Mutex<bool>,
        last_message: Mutex<Option<(String, String)>>,
    }
    impl MockSessionControl {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn is_locked(&self) -> bool {
            *self.locked.lock().expect("lock")
        }
        /// The `(title, detail)` of the most recent `show_lock`, if any.
        pub fn last_message(&self) -> Option<(String, String)> {
            self.last_message.lock().expect("lock").clone()
        }
    }
    #[async_trait]
    impl SessionControl for MockSessionControl {
        async fn show_lock(&self, title: &str, detail: &str) -> SysResult<()> {
            *self.locked.lock().expect("lock") = true;
            *self.last_message.lock().expect("lock") =
                Some((title.to_string(), detail.to_string()));
            Ok(())
        }
        async fn hide_lock(&self) -> SysResult<()> {
            *self.locked.lock().expect("lock") = false;
            Ok(())
        }
    }

    /// Mock VT control.
    #[derive(Default)]
    pub struct MockVtControl {
        switching: Mutex<bool>,
    }
    impl MockVtControl {
        pub fn new() -> Self {
            Self {
                switching: Mutex::new(true),
            }
        }
        pub fn switching_enabled(&self) -> bool {
            *self.switching.lock().expect("lock")
        }
    }
    #[async_trait]
    impl VtControl for MockVtControl {
        async fn set_vt_switching(&self, enabled: bool) -> SysResult<()> {
            *self.switching.lock().expect("lock") = enabled;
            Ok(())
        }
        async fn activate_vt(&self, _vt: u32) -> SysResult<()> {
            Ok(())
        }
    }

    macro_rules! trivial_mock {
        ($name:ident) => {
            #[derive(Default)]
            pub struct $name;
        };
    }
    trivial_mock!(MockMountOps);
    trivial_mock!(MockPolkitOps);
    trivial_mock!(MockAccountOps);
    trivial_mock!(MockSystemctlOps);

    #[async_trait]
    impl MountOps for MockMountOps {
        async fn read_options(&self, _target: &str) -> SysResult<Vec<String>> {
            Ok(vec!["noexec".into(), "nosuid".into(), "nodev".into()])
        }
    }
    #[async_trait]
    impl PolkitOps for MockPolkitOps {
        async fn rules_present(&self) -> SysResult<bool> {
            Ok(true)
        }
    }
    #[async_trait]
    impl AccountOps for MockAccountOps {
        async fn in_admin_group(&self, _user: &str) -> SysResult<bool> {
            Ok(false)
        }
    }
    #[async_trait]
    impl SystemctlOps for MockSystemctlOps {
        async fn is_active(&self, _unit: &str) -> SysResult<bool> {
            Ok(true)
        }
    }

    /// Records the last-written Firefox policy document + whether cleared.
    #[derive(Default)]
    pub struct MockWebPolicyOps {
        last: Mutex<Option<String>>,
        cleared: Mutex<bool>,
    }
    impl MockWebPolicyOps {
        pub fn new() -> Self {
            Self::default()
        }
        /// The last policy document written (None if never).
        pub fn last_policies(&self) -> Option<String> {
            self.last.lock().expect("lock").clone()
        }
        pub fn was_cleared(&self) -> bool {
            *self.cleared.lock().expect("lock")
        }
    }
    #[async_trait]
    impl WebPolicyOps for MockWebPolicyOps {
        async fn write_policies(&self, policies_json: &str) -> SysResult<()> {
            *self.last.lock().expect("lock") = Some(policies_json.to_string());
            Ok(())
        }
        async fn clear_policies(&self) -> SysResult<()> {
            *self.cleared.lock().expect("lock") = true;
            Ok(())
        }
    }

    /// Records the last-applied DNS plan + whether cleared.
    #[derive(Default)]
    pub struct MockDnsFilterOps {
        last: Mutex<Option<String>>,
        cleared: Mutex<bool>,
    }
    impl MockDnsFilterOps {
        pub fn new() -> Self {
            Self::default()
        }
        /// The last DNS plan applied (None if never).
        pub fn last_plan(&self) -> Option<String> {
            self.last.lock().expect("lock").clone()
        }
        pub fn was_cleared(&self) -> bool {
            *self.cleared.lock().expect("lock")
        }
    }
    #[async_trait]
    impl DnsFilterOps for MockDnsFilterOps {
        async fn apply_plan(&self, plan_json: &str) -> SysResult<()> {
            *self.last.lock().expect("lock") = Some(plan_json.to_string());
            Ok(())
        }
        async fn clear(&self) -> SysResult<()> {
            *self.cleared.lock().expect("lock") = true;
            Ok(())
        }
    }
}

#[cfg(feature = "mock")]
pub use mock::{
    MockAccountOps, MockApprovedExecStore, MockCgroupFreezer, MockDenialWatch, MockDnsFilterOps,
    MockExecGate, MockFlatpakOps, MockMountOps, MockPolkitOps, MockSessionControl,
    MockSystemctlOps, MockTrustDb, MockVtControl, MockWebPolicyOps,
};

// ---------------------------------------------------------------------------
// Real stubs (compile-only).
// ---------------------------------------------------------------------------

#[cfg(feature = "real-os")]
mod real {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Mutex;

    use super::*;
    use crate::error::SysError;
    use crate::fsutil::{atomic_write, hex_bytes, io_err};

    // The two privileged state roots. `with_base` overrides them for the
    // headless filesystem tests; `Default` uses the production locations.
    const CHARTER_BASE: &str = "/var/lib/charter";
    const FIREFOX_POLICY_DIR: &str = "/etc/firefox/policies";

    /// Hard ceiling on a candidate binary handed to `inspect` / `admit`.
    ///
    /// Both used to `fs::read` the whole file to hash it, with no size check
    /// anywhere before the read — `InspectResult.size` was computed *from* the
    /// buffer, after the fact. A managed child needed only
    /// `fallocate -l 64G ~/big.bin && charter run ~/big.bin`: the file is
    /// regular, inside their own home and readable by them, so every
    /// confused-deputy guard passes and **root** charterd allocates 64 GiB on
    /// the request path, before any guardian approval is involved. The OOM
    /// killer then takes the enforcer. 512 MiB is far above any real desktop
    /// binary and is now refused outright rather than allocated.
    const MAX_CANDIDATE_BYTES: u64 = 512 * 1024 * 1024;

    /// The streaming buffer. The point of the fix: the file is never resident.
    const CANDIDATE_CHUNK_BYTES: usize = 64 * 1024;

    /// Open a candidate named by PATH, so that nothing about it can block and
    /// nothing about it can be a non-regular file.
    ///
    /// # Why the open, and not a `stat`
    ///
    /// The old shape was `fs::metadata(path)` (which FOLLOWS a symlink, and
    /// reports `len == 0` for a FIFO, so the ceiling check waved it through)
    /// and then a plain `File::open`. Opening a FIFO read-only **blocks until a
    /// writer appears** — forever, if none ever does — and every caller of this
    /// is synchronous inside an async tick. A FIFO at the candidate path was
    /// therefore enough to park the enforcer's tick until `WatchdogSec` killed
    /// it, and `ExecStopPost --thaw-all` then unfroze every managed child: a
    /// ward-reachable path from `mkfifo` to "enforcement off".
    ///
    /// So the open comes FIRST, with `O_NONBLOCK` (a FIFO opens instantly
    /// instead of waiting for a writer; a device node does not run its blocking
    /// open path either) and `O_CLOEXEC`, and the kind question is then asked of
    /// the DESCRIPTOR — `fstat`, which cannot be raced by a swap of the name.
    /// Only a regular file survives, and for a regular file `O_NONBLOCK` is a
    /// no-op. Missing is [`SysError::NotFound`] (terminal: "the file could not
    /// be read"); anything else non-regular, and anything over the ceiling, is
    /// [`SysError::Unsupported`], which the exec enactor also treats as
    /// terminal — a FIFO, a directory and a 64 GiB candidate are none of them
    /// going to get better on a retry.
    fn open_candidate(path: &Path) -> SysResult<fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let f = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(SysError::NotFound),
            Err(e) => return Err(io_err("open candidate", e)),
        };
        let meta = f.metadata().map_err(|e| io_err("fstat candidate", e))?;
        if !meta.is_file() {
            return Err(SysError::Unsupported(
                "candidate is not a regular file".into(),
            ));
        }
        if meta.len() > MAX_CANDIDATE_BYTES {
            return Err(too_large(meta.len()));
        }
        Ok(f)
    }

    fn too_large(len: u64) -> SysError {
        SysError::Unsupported(format!(
            "candidate is {len} bytes, over the {MAX_CANDIDATE_BYTES}-byte ceiling"
        ))
    }

    /// The ceiling asked of an **already-open** descriptor (`fstat`), so the
    /// ceiling and the bytes are about one file. A candidate opened by the
    /// confused-deputy guard arrives here, never a path.
    ///
    /// The regular-file question is NOT re-asked: every descriptor that reaches
    /// here came either from [`open_candidate`] or from the exec guard's
    /// `openat2`, and both `fstat` it before handing it on.
    fn candidate_size_fd(f: &fs::File) -> SysResult<u64> {
        let meta = f.metadata().map_err(|e| io_err("fstat candidate", e))?;
        if meta.len() > MAX_CANDIDATE_BYTES {
            return Err(too_large(meta.len()));
        }
        Ok(meta.len())
    }

    /// Stream an already-open candidate from byte 0 through sha256 in
    /// [`CANDIDATE_CHUNK_BYTES`] chunks, optionally writing each chunk into
    /// `sink` as it goes, and return `(sha256_hex, bytes_read)`. Peak memory is
    /// one chunk, whatever the file.
    fn stream_open_file(f: &fs::File, sink: Option<&mut fs::File>) -> SysResult<(String, u64)> {
        use std::io::{Seek as _, SeekFrom};
        // `&File` is both Read and Seek; rewinding leaves the CALLER's handle
        // usable for a second pass (inspect then admit off the same fd).
        let mut r: &fs::File = f;
        r.seek(SeekFrom::Start(0))
            .map_err(|e| io_err("rewind candidate", e))?;
        stream_reader(r, sink)
    }

    /// The streaming loop itself, over whatever the bytes come from.
    ///
    /// The ceiling is re-checked *as we read*, not only at the `stat`: a file
    /// that grows between the two (the child appending while we copy) must not
    /// get an unbounded read through the back door.
    fn stream_reader<R: std::io::Read>(
        mut f: R,
        mut sink: Option<&mut fs::File>,
    ) -> SysResult<(String, u64)> {
        use sha2::{Digest as _, Sha256};
        use std::io::Write as _;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; CANDIDATE_CHUNK_BYTES];
        let mut total: u64 = 0;
        loop {
            let n = f.read(&mut buf).map_err(|e| io_err("read candidate", e))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_CANDIDATE_BYTES {
                return Err(too_large(total));
            }
            hasher.update(&buf[..n]);
            if let Some(w) = sink.as_deref_mut() {
                w.write_all(&buf[..n])
                    .map_err(|e| io_err("write candidate", e))?;
            }
        }
        let digest: [u8; 32] = hasher.finalize().into();
        Ok((hex_bytes(&digest), total))
    }

    /// A staging path no concurrent admit can collide with (pid + a process-
    /// local counter). It lives in the store dir so the final `rename` stays on
    /// one filesystem, and it is removed on every failure path.
    fn staging_path(store_dir: &Path) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        store_dir.join(format!(
            ".admit-{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    // ---- OS-query ports (pure parse/interpret core + thin IO) -------------

    /// Admin groups the managed user must NOT belong to (charter-setup strips
    /// these; `RealAccountOps` re-checks). Mirrors the `charter-setup` list.
    const ADMIN_GROUPS: &[&str] = &["sudo", "adm", "lpadmin"];

    /// Comma-split mount options of the LAST `/proc/mounts` line whose mount
    /// point equals `target` (the effective mount under any overmount), or
    /// `None` if `target` is not a mount point.
    fn parse_mount_options(mounts: &str, target: &str) -> Option<Vec<String>> {
        let mut found = None;
        for line in mounts.lines() {
            // fields: device mountpoint fstype options dump pass
            let mut it = line.split_whitespace();
            let (_dev, mp, _fs, opts) = (it.next(), it.next(), it.next(), it.next());
            if mp == Some(target) {
                if let Some(opts) = opts {
                    found = Some(opts.split(',').map(|s| s.to_string()).collect());
                }
            }
        }
        found
    }

    /// True if `user` is listed as a member of any `admin_groups` entry in an
    /// `/etc/group` document (`name:passwd:gid:member,member,...`).
    fn user_in_admin_group(group_file: &str, user: &str, admin_groups: &[&str]) -> bool {
        for line in group_file.lines() {
            let mut parts = line.splitn(4, ':');
            let name = parts.next().unwrap_or("");
            if !admin_groups.contains(&name) {
                continue;
            }
            let members = parts.nth(2).unwrap_or(""); // skip passwd + gid
            if members.split(',').any(|m| m == user) {
                return true;
            }
        }
        false
    }

    /// Interpret `systemctl is-active <unit>` output (only `active` is up).
    fn interpret_is_active(stdout: &str) -> bool {
        stdout.trim() == "active"
    }

    /// `/proc/mounts` reader. The core ([`parse_mount_options`]) is verified
    /// headlessly; the trait method reads the live mount table.
    #[derive(Default)]
    pub struct RealMountOps;
    #[async_trait]
    impl MountOps for RealMountOps {
        async fn read_options(&self, target: &str) -> SysResult<Vec<String>> {
            let mounts =
                fs::read_to_string("/proc/mounts").map_err(|e| io_err("read mounts", e))?;
            parse_mount_options(&mounts, target).ok_or(SysError::NotFound)
        }
    }

    /// `/etc/group` admin-membership checker (core verified headlessly). Reads
    /// the file-backed group db; NSS-only groups are out of scope (the managed
    /// admin groups are file-based on the target distro).
    #[derive(Default)]
    pub struct RealAccountOps;
    #[async_trait]
    impl AccountOps for RealAccountOps {
        async fn in_admin_group(&self, user: &str) -> SysResult<bool> {
            let group = fs::read_to_string("/etc/group").map_err(|e| io_err("read group", e))?;
            Ok(user_in_admin_group(&group, user, ADMIN_GROUPS))
        }
    }

    /// `systemctl is-active` wrapper (interpretation verified headlessly; the
    /// exec is VM-verified).
    #[derive(Default)]
    pub struct RealSystemctlOps;
    #[async_trait]
    impl SystemctlOps for RealSystemctlOps {
        async fn is_active(&self, unit: &str) -> SysResult<bool> {
            let out = Command::new("systemctl")
                .arg("is-active")
                .arg(unit)
                .output()
                .map_err(|e| io_err("systemctl is-active", e))?;
            // `is-active` exits non-zero for inactive; the word on stdout is the
            // source of truth either way.
            Ok(interpret_is_active(&String::from_utf8_lossy(&out.stdout)))
        }
    }

    /// Charter polkit-rules presence check (a file existence test, redirectable
    /// for tests via [`with_path`](RealPolkitOps::with_path)).
    pub struct RealPolkitOps {
        path: PathBuf,
    }
    impl Default for RealPolkitOps {
        fn default() -> Self {
            Self {
                path: "/etc/polkit-1/rules.d/49-charter.rules".into(),
            }
        }
    }
    impl RealPolkitOps {
        /// Test/override constructor: point at a specific rules file.
        pub fn with_path(path: impl Into<PathBuf>) -> Self {
            Self { path: path.into() }
        }
    }
    #[async_trait]
    impl PolkitOps for RealPolkitOps {
        async fn rules_present(&self) -> SysResult<bool> {
            Ok(self.path.is_file())
        }
    }

    // ---- flatpak (system install via the flatpak CLI, args-array only) ----

    /// Absolute path of an approved binary in the content-addressed store
    /// (mirrors `RealApprovedExecStore` + the fapolicyd allow-anchor).
    fn approved_bin_path(sha256_hex: &str) -> String {
        format!("{CHARTER_BASE}/approved/{sha256_hex}/run")
    }

    /// `flatpak install` argv — system scope, fully non-interactive, never a
    /// shell (no string interpolation reaches a `sh -c`).
    fn flatpak_install_argv(reference: &str) -> Vec<String> {
        vec![
            "install".into(),
            "--system".into(),
            "--noninteractive".into(),
            "--assumeyes".into(),
            "flathub".into(),
            reference.into(),
        ]
    }

    /// Parse `flatpak list --columns=application` output into app ids.
    fn parse_installed_refs(stdout: &str) -> Vec<String> {
        stdout
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect()
    }

    fn run_ok(cmd: &str, args: &[String]) -> SysResult<std::process::Output> {
        Command::new(cmd)
            .args(args)
            .output()
            .map_err(|e| io_err(cmd, e))
    }

    /// System flatpak install/query via the `flatpak` CLI. Command construction
    /// and the installed-list parse are verified headlessly; the execs (and the
    /// `remote-info`/`--show-permissions` output parsing, which is version-
    /// sensitive) are VM-verified.
    #[derive(Default)]
    pub struct RealFlatpakOps;
    #[async_trait]
    impl FlatpakOps for RealFlatpakOps {
        async fn resolve(&self, reference: &str) -> SysResult<FlatpakAppInfo> {
            let out = run_ok(
                "flatpak",
                &[
                    "remote-info".into(),
                    "--system".into(),
                    "flathub".into(),
                    reference.into(),
                ],
            )?;
            if !out.status.success() {
                return Err(SysError::NotFound);
            }
            // Name/permissions parsing is VM-refined; fall back to the reference.
            Ok(FlatpakAppInfo {
                reference: reference.to_string(),
                name: reference.to_string(),
                permissions: self.app_permissions(reference).await.unwrap_or_default(),
            })
        }
        async fn is_installed_system(&self, reference: &str) -> SysResult<bool> {
            let out = run_ok(
                "flatpak",
                &[
                    "list".into(),
                    "--system".into(),
                    "--app".into(),
                    "--columns=application".into(),
                ],
            )?;
            Ok(parse_installed_refs(&String::from_utf8_lossy(&out.stdout))
                .iter()
                .any(|r| r == reference))
        }
        async fn install_system(&self, reference: &str) -> SysResult<()> {
            let out = run_ok("flatpak", &flatpak_install_argv(reference))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(SysError::Io(format!(
                    "flatpak install failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            }
        }
        async fn app_permissions(&self, reference: &str) -> SysResult<Vec<String>> {
            let out = run_ok(
                "flatpak",
                &["info".into(), "--show-permissions".into(), reference.into()],
            )?;
            Ok(String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect())
        }
    }

    // ---- fapolicyd (trust db + denial watch) ------------------------------

    /// `fapolicyd-cli --file add <path> --trust-file charter` argv.
    fn trust_delete_argv(path: &str) -> Vec<String> {
        vec![
            "--file".into(),
            "delete".into(),
            path.into(),
            "--trust-file".into(),
            "charter".into(),
        ]
    }

    fn trust_add_argv(path: &str) -> Vec<String> {
        vec![
            "--file".into(),
            "add".into(),
            path.into(),
            "--trust-file".into(),
            "charter".into(),
        ]
    }

    /// True if `path` appears as a whitespace token in a `fapolicyd-cli
    /// --dump-db` document (i.e. it is a trusted entry).
    fn trust_db_contains(dump: &str, path: &str) -> bool {
        dump.lines()
            .any(|l| l.split_whitespace().any(|tok| tok == path))
    }

    /// Extract the `path=` value from a fapolicyd denial log line.
    fn parse_denial_path(line: &str) -> Option<String> {
        line.split_whitespace()
            .find_map(|tok| tok.strip_prefix("path="))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    /// fapolicyd trust-DB writer: trusts the approved binary at its store path by
    /// adding it to the Charter trust file, then reloads. argv + path are
    /// verified headlessly; the exec/reload is VM-verified.
    #[derive(Default)]
    pub struct RealTrustDb;
    #[async_trait]
    impl TrustDb for RealTrustDb {
        async fn trust_hash(&self, sha256_hex: &str) -> SysResult<()> {
            self.trust_path(&approved_bin_path(sha256_hex), sha256_hex)
                .await
        }
        async fn untrust_path(&self, path: &str) -> SysResult<()> {
            let del = run_ok("fapolicyd-cli", &trust_delete_argv(path))?;
            // Already absent is withdrawn.
            let _ = del;
            let upd = run_ok("fapolicyd-cli", &["--update".into()])?;
            if upd.status.success() {
                Ok(())
            } else {
                Err(SysError::Io("fapolicyd reload failed".into()))
            }
        }
        async fn trust_path(&self, path: &str, _sha256_hex: &str) -> SysResult<()> {
            let add = run_ok("fapolicyd-cli", &trust_add_argv(path))?;
            if !add.status.success() {
                return Err(SysError::Io(format!(
                    "fapolicyd trust add failed: {}",
                    String::from_utf8_lossy(&add.stderr).trim()
                )));
            }
            let upd = run_ok("fapolicyd-cli", &["--update".into()])?;
            if upd.status.success() {
                Ok(())
            } else {
                Err(SysError::Io("fapolicyd reload failed".into()))
            }
        }
    }

    /// Execution-gate query: a path is blocked unless it is a trusted entry in
    /// the fapolicyd trust db. The dump parse is verified headlessly; the
    /// `--dump-db` exec is VM-verified.
    #[derive(Default)]
    pub struct RealExecGate;
    #[async_trait]
    impl ExecGate for RealExecGate {
        async fn is_blocked(&self, path: &str) -> SysResult<bool> {
            let out = run_ok("fapolicyd-cli", &["--dump-db".into()])?;
            Ok(!trust_db_contains(
                &String::from_utf8_lossy(&out.stdout),
                path,
            ))
        }
    }

    /// The most recent denial's path in a block of fapolicyd log lines.
    fn last_denial(lines: &str) -> Option<String> {
        lines
            .lines()
            .rev()
            .find(|l| l.contains("dec=deny"))
            .and_then(parse_denial_path)
    }

    /// fapolicyd denial watch: surfaces the most recent blocked-exec path so
    /// charterd can prompt instead of failing silently. fapolicyd writes its
    /// `deny_log` decisions to syslog, i.e. the journal (`_COMM=fapolicyd`);
    /// it never writes the log file below, which is kept only as a fallback
    /// for hosts without journald. The line parse is verified headlessly; the
    /// journal read is VM-verified.
    const FAPOLICYD_DENY_LOG: &str = "/var/log/fapolicyd-access.log";
    pub struct RealDenialWatch {
        log: PathBuf,
    }
    impl Default for RealDenialWatch {
        fn default() -> Self {
            Self {
                log: FAPOLICYD_DENY_LOG.into(),
            }
        }
    }
    #[async_trait]
    impl DenialWatch for RealDenialWatch {
        async fn next_denial(&self) -> SysResult<Option<String>> {
            // Best-effort: the tail of fapolicyd's journal, else the log file.
            // A durable cursor (journal seek) is VM-wired.
            if let Ok(out) = Command::new("journalctl")
                .args([
                    "_COMM=fapolicyd",
                    "-o",
                    "cat",
                    "-n",
                    "200",
                    "--no-pager",
                    "-q",
                ])
                .output()
            {
                if out.status.success() {
                    return Ok(last_denial(&String::from_utf8_lossy(&out.stdout)));
                }
            }
            let content = match fs::read_to_string(&self.log) {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(io_err("read deny log", e)),
            };
            Ok(last_denial(&content))
        }
    }

    // ---- cgroup-v2 freezer (sysfs write) ----------------------------------

    /// cgroup-v2 app-slice freezer. Writes `1`/`0` to `<root>/<target>/
    /// cgroup.freeze` (production root `/sys/fs/cgroup`; `with_root` redirects
    /// for tests). The freeze target is always the managed app slice — the
    /// caller (`charterd`) guards that it is never charterd/lock.
    pub struct RealCgroupFreezer {
        root: PathBuf,
    }
    impl Default for RealCgroupFreezer {
        fn default() -> Self {
            Self {
                root: "/sys/fs/cgroup".into(),
            }
        }
    }
    impl RealCgroupFreezer {
        /// Test/override constructor: redirect the cgroup root.
        pub fn with_root(root: impl Into<PathBuf>) -> Self {
            Self { root: root.into() }
        }
        fn freeze_file(&self, target: &str) -> PathBuf {
            self.root.join(target).join("cgroup.freeze")
        }
        fn set(&self, target: &str, value: &str) -> SysResult<()> {
            // Direct write — cgroup.freeze is a kernel pseudo-file (no atomic
            // temp+rename; the cgroup dir is created by systemd, not us).
            fs::write(self.freeze_file(target), value).map_err(|e| io_err("cgroup.freeze", e))
        }
    }
    #[async_trait]
    impl CgroupFreezer for RealCgroupFreezer {
        async fn freeze(&self, target: &str) -> SysResult<()> {
            self.set(target, "1")
        }
        async fn thaw(&self, target: &str) -> SysResult<()> {
            self.set(target, "0")
        }
        async fn exists(&self, target: &str) -> bool {
            // systemd creates the slice + its `cgroup.freeze` when the user has a
            // live session; its presence is our "there is something to freeze".
            self.freeze_file(target).exists()
        }
    }
    /// Root-owned content-addressed exec store. A ward's approved binary lives
    /// at `<base>/approved/<uid>/<sha256>/run` and its launcher at
    /// `/usr/share/applications/charter-approved-<uid>-<sha256>.desktop`, where
    /// the ward's menu looks (`<base>/applications` for tests), with `TryExec=`
    /// so no other account's menu shows it. `admit` re-hashes the **copied**
    /// bytes (TOCTOU close) and stores under the sha256 filename — `meta.name`
    /// is validated and only ever reaches the desktop-entry `Name=`, never a
    /// path. The production root is `/var/lib/charter`, matching the fapolicyd
    /// allow-anchor.
    ///
    /// An entry from before per-ward storage, `<base>/approved/<sha256>/run`,
    /// is left where it is and keeps working for every ward: which ward it was
    /// granted to was never recorded.
    ///
    /// `harden` (on for `Default`, off for `with_base` tests) drives the
    /// root-only belt-and-braces: `approved/` is traversable but not listable
    /// (0711); `approved/<uid>/` is root's 0700 with an ACL letting that ward
    /// alone traverse it (not list it), so no sibling can reach the entry
    /// whatever their groups; each entry and binary is root-owned 0755, so
    /// the ward can run what was approved but change none of it, and the
    /// binary is `chattr +i` immutable. `chattr` is best-effort (ignored when
    /// unprivileged); a filesystem without ACLs refuses the admit.
    pub struct RealApprovedExecStore {
        base: PathBuf,
        apps: PathBuf,
        harden: bool,
    }
    fn is_sha_hex(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }

    /// The `system.posix_acl_access` value for a root-owned directory that
    /// `uid` alone may traverse: owner rwx, `uid` --x, group and other none,
    /// mask --x (version 2; entries of tag, perm, id, little-endian).
    pub(crate) fn ward_acl_xattr(uid: u32) -> Vec<u8> {
        const UNDEFINED: u32 = u32::MAX;
        let entries: [(u16, u16, u32); 5] = [
            (0x01, 7, UNDEFINED), // ACL_USER_OBJ
            (0x02, 1, uid),       // ACL_USER
            (0x04, 0, UNDEFINED), // ACL_GROUP_OBJ
            (0x10, 1, UNDEFINED), // ACL_MASK
            (0x20, 0, UNDEFINED), // ACL_OTHER
        ];
        let mut v = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            v.extend_from_slice(&tag.to_le_bytes());
            v.extend_from_slice(&perm.to_le_bytes());
            v.extend_from_slice(&id.to_le_bytes());
        }
        v
    }

    const ACL_ACCESS: &std::ffi::CStr = c"system.posix_acl_access";

    fn set_ward_acl(dir: &Path, uid: u32) -> SysResult<()> {
        use std::os::unix::ffi::OsStrExt as _;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| SysError::Conflict("path has a NUL".into()))?;
        let v = ward_acl_xattr(uid);
        // SAFETY: valid C strings and a buffer of the length given.
        let rc = unsafe {
            libc::setxattr(
                c.as_ptr(),
                ACL_ACCESS.as_ptr(),
                v.as_ptr().cast(),
                v.len(),
                0,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            let e = std::io::Error::last_os_error();
            // Retrying cannot help on a filesystem without ACLs, so say what
            // would, rather than fail the same way for ever.
            Err(match e.raw_os_error() {
                Some(libc::EOPNOTSUPP) => SysError::Unsupported(format!(
                    "{} is on a filesystem without ACL support, so an approved program \
                     cannot be kept to one child",
                    dir.display()
                )),
                _ => io_err("set the ward store's ACL", e),
            })
        }
    }

    /// Where an approved program's launcher goes: a directory every desktop
    /// menu reads (and charterd's unit can write).
    const APPROVED_LAUNCHER_DIR: &str = "/usr/share/applications";
    impl Default for RealApprovedExecStore {
        fn default() -> Self {
            Self {
                base: CHARTER_BASE.into(),
                apps: APPROVED_LAUNCHER_DIR.into(),
                harden: true,
            }
        }
    }
    impl RealApprovedExecStore {
        /// Test/override constructor: redirect the store root and skip the
        /// root-only hardening (so headless tests run unprivileged + clean up).
        pub fn with_base(base: impl Into<PathBuf>) -> Self {
            let base = base.into();
            Self {
                apps: base.join("applications"),
                base,
                harden: false,
            }
        }
        /// [`with_base`](Self::with_base) with the modes applied, so a test
        /// can check what another uid may do with the result.
        #[cfg(test)]
        fn with_base_hardened(base: impl Into<PathBuf>) -> Self {
            Self {
                harden: true,
                ..Self::with_base(base)
            }
        }
        fn store_dir(&self) -> PathBuf {
            self.base.join("approved")
        }
        fn apps_dir(&self) -> PathBuf {
            self.apps.clone()
        }
        fn bin_path(&self, sha256_hex: &str) -> PathBuf {
            self.store_dir().join(sha256_hex).join("run")
        }
        fn launcher_path(&self, sha256_hex: &str) -> PathBuf {
            self.apps_dir()
                .join(format!("charter-approved-{sha256_hex}.desktop"))
        }
        fn ward_dir(&self, uid: u32) -> PathBuf {
            self.store_dir().join(uid.to_string())
        }
        fn ward_bin(&self, uid: u32, sha256_hex: &str) -> PathBuf {
            self.ward_dir(uid).join(sha256_hex).join("run")
        }
        fn ward_launcher_path(&self, uid: u32, sha256_hex: &str) -> PathBuf {
            self.apps_dir()
                .join(format!("charter-approved-{uid}-{sha256_hex}.desktop"))
        }
        /// `approved/<uid>/`: root's, 0700, and (hardened) an ACL giving that
        /// ward alone search permission. Created before anything goes in it.
        fn prepare_ward_dir(&self, uid: u32) -> SysResult<()> {
            use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
            let dir = self.ward_dir(uid);
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_err("create ward store", e)),
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| io_err("chmod ward store", e))?;
            if self.harden {
                set_ward_acl(&dir, uid)?;
            }
            Ok(())
        }
        /// Set `path`'s mode, lifting and restoring `chattr +i` around it
        /// (an immutable file refuses chmod, even to root).
        fn set_mode(&self, path: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt as _;
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            if meta.file_type().is_symlink() || meta.permissions().mode() & 0o7777 == mode {
                return;
            }
            let file = meta.is_file();
            if file {
                self.set_immutable(path, false);
            }
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            if file {
                self.set_immutable(path, true);
            }
        }
        /// Entry 0755, binary 0755 (immutable).
        fn assert_entry_modes(&self, entry: &Path) {
            self.set_mode(entry, 0o755);
            self.set_mode(&entry.join("run"), 0o755);
        }
        /// Best-effort `chattr +i/-i` (root-only; ignored otherwise).
        fn set_immutable(&self, path: &Path, immutable: bool) {
            if !self.harden {
                return;
            }
            let flag = if immutable { "+i" } else { "-i" };
            let _ = Command::new("chattr")
                .arg(flag)
                .arg(path)
                .stderr(std::process::Stdio::null())
                .status();
        }

        /// The path-taking route. It goes through [`open_candidate`], which
        /// opens `O_NONBLOCK` and refuses anything the `fstat` says is not a
        /// regular file, so a FIFO cannot park this call — and the ceiling is
        /// answered off that same descriptor, before a byte is read.
        fn inspect_impl(&self, src_path: &str) -> SysResult<InspectResult> {
            let f = open_candidate(Path::new(src_path))?;
            self.inspect_from_file_impl(&f)
        }
        /// [`inspect_impl`](Self::inspect_impl) over the descriptor the
        /// confused-deputy guard opened, so the file that was checked is the
        /// file that is hashed — nothing is re-opened by path in between.
        fn inspect_from_file_impl(&self, src: &fs::File) -> SysResult<InspectResult> {
            candidate_size_fd(src)?;
            let (sha256, size) = stream_open_file(src, None)?;
            Ok(InspectResult { sha256, size })
        }
        fn contains_impl(&self, sha256_hex: &str) -> SysResult<bool> {
            Ok(self.bin_path(sha256_hex).is_file())
        }
        fn admit_impl(
            &self,
            src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            let f = open_candidate(Path::new(src_path))?;
            self.admit_from(&f, expected_sha256, meta, None)
        }
        /// The one admit body. Its source is ALWAYS a descriptor: either the
        /// one the exec guard opened under `openat2(RESOLVE_BENEATH)`, or the
        /// one [`open_candidate`] opened for a path-taking caller. There is no
        /// route through here that opens a name while it copies.
        fn admit_from(
            &self,
            src: &fs::File,
            expected_sha256: &str,
            meta: &AdmitMeta,
            owner: Option<u32>,
        ) -> SysResult<()> {
            // Validate the display name BEFORE anything reaches the filesystem.
            validate_display_name(&meta.name)
                .map_err(|_| SysError::Conflict("invalid display name".into()))?;
            // Copy the bytes NOW and re-hash exactly what we will store (TOCTOU
            // close: a later mutation of the source cannot affect stored bytes).
            // Streamed, not buffered — and, as in `inspect`, refused on size
            // before a byte is read. The old code held the whole candidate
            // TWICE over (the read buffer plus `atomic_write`'s copy).
            candidate_size_fd(src)?;
            let store_dir = self.store_dir();
            fs::create_dir_all(&store_dir).map_err(|e| io_err("create_dir_all approved", e))?;
            if self.harden {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&store_dir, fs::Permissions::from_mode(0o711));
            }
            if let Some(uid) = owner {
                self.prepare_ward_dir(uid)?;
            }
            // Stage the copy under the store dir (same filesystem as the final
            // path, so the rename is atomic) and hash it as it lands.
            let staging = staging_path(&store_dir);
            let actual = {
                use std::os::unix::fs::OpenOptionsExt as _;
                // 0600 from the moment it exists — the staged copy is a
                // not-yet-verified binary and must never be reachable, however
                // briefly, by anyone but us.
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&staging)
                    .map_err(|e| io_err("create admit staging", e))?;
                let streamed = stream_open_file(src, Some(&mut f));
                match streamed.and_then(|(sha, _)| {
                    f.sync_all().map_err(|e| io_err("fsync admit staging", e))?;
                    Ok(sha)
                }) {
                    Ok(sha) => sha,
                    Err(e) => {
                        drop(f);
                        let _ = fs::remove_file(&staging);
                        return Err(e);
                    }
                }
            };
            if actual != expected_sha256 {
                let _ = fs::remove_file(&staging); // nothing stored
                return Err(SysError::Conflict("hash mismatch".into()));
            }
            let dst = match owner {
                Some(uid) => self.ward_bin(uid, &actual),
                None => self.bin_path(&actual),
            };
            if let Some(parent) = dst.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    let _ = fs::remove_file(&staging);
                    return Err(io_err("create_dir_all approved", e));
                }
            }
            if let Err(e) = fs::rename(&staging, &dst) {
                let _ = fs::remove_file(&staging);
                return Err(io_err("rename admitted binary", e));
            }
            // Hardening: the ward may reach and run this entry, never list,
            // write or replace anything; then immutable.
            if self.harden {
                use std::os::unix::fs::PermissionsExt;
                if let Some(entry) = dst.parent() {
                    let _ = fs::set_permissions(entry, fs::Permissions::from_mode(0o755));
                }
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
            }
            self.set_immutable(&dst, true);
            Ok(())
        }
        fn launcher_for_impl(&self, uid: u32, sha256_hex: &str, name: &str) -> SysResult<()> {
            let escaped = desktop_escape(name);
            let exec = self.ward_bin(uid, sha256_hex);
            let desktop = format!(
                "[Desktop Entry]\nType=Application\nName={escaped}\nExec={0}\nTryExec={0}\n",
                exec.display()
            );
            atomic_write(
                &self.ward_launcher_path(uid, sha256_hex),
                desktop.as_bytes(),
            )
        }
        /// Re-apply every mode in the store; returns the shared entries from
        /// before per-ward storage.
        fn reassert_impl(&self) -> SysResult<Vec<String>> {
            let store = self.store_dir();
            let rd = match fs::read_dir(&store) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
                Err(e) => return Err(io_err("read_dir approved", e)),
            };
            if self.harden {
                self.set_mode(&store, 0o711);
            }
            let mut shared = Vec::new();
            for entry in rd.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let path = entry.path();
                if let Ok(uid) = name.parse::<u32>() {
                    if self.harden {
                        // One store that will not take its modes must not
                        // leave the others unrepaired.
                        if let Err(e) = self.prepare_ward_dir(uid) {
                            eprintln!("charterd: approved programs of uid {uid}: {e}");
                        }
                    }
                    for e in fs::read_dir(&path).into_iter().flatten().flatten() {
                        if self.harden {
                            self.assert_entry_modes(&e.path());
                        }
                    }
                } else if is_sha_hex(&name) && path.join("run").is_file() {
                    if self.harden {
                        self.assert_entry_modes(&path);
                    }
                    shared.push(name);
                }
            }
            shared.sort();
            Ok(shared)
        }
        fn list_owned_impl(&self) -> SysResult<Vec<(Option<u32>, String)>> {
            let mut out: Vec<(Option<u32>, String)> =
                self.list_impl()?.into_iter().map(|h| (None, h)).collect();
            let rd = match fs::read_dir(self.store_dir()) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
                Err(e) => return Err(io_err("read_dir approved", e)),
            };
            for entry in rd.flatten() {
                let Some(uid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                for e in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                    if let Some(h) = e.file_name().to_str().filter(|h| is_sha_hex(h)) {
                        if e.path().join("run").is_file() {
                            out.push((Some(uid), h.to_string()));
                        }
                    }
                }
            }
            out.sort();
            Ok(out)
        }
        fn withdraw_impl(&self, owner: Option<u32>, sha256_hex: &str) -> SysResult<String> {
            if !is_sha_hex(sha256_hex) {
                return Err(SysError::Conflict("not a sha256".into()));
            }
            let Some(uid) = owner else {
                self.remove_impl(sha256_hex)?;
                return Ok(self.bin_path(sha256_hex).to_string_lossy().into_owned());
            };
            let bin = self.ward_bin(uid, sha256_hex);
            self.set_immutable(&bin, false);
            match fs::remove_dir_all(self.ward_dir(uid).join(sha256_hex)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("remove approved", e)),
            }
            match fs::remove_file(self.ward_launcher_path(uid, sha256_hex)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("remove launcher", e)),
            }
            Ok(bin.to_string_lossy().into_owned())
        }
        fn launcher_impl(&self, sha256_hex: &str, name: &str) -> SysResult<()> {
            let escaped = desktop_escape(name);
            let exec = self.bin_path(sha256_hex);
            let desktop = format!(
                "[Desktop Entry]\nType=Application\nName={escaped}\nExec={}\n",
                exec.display()
            );
            atomic_write(&self.launcher_path(sha256_hex), desktop.as_bytes())
        }
        fn list_impl(&self) -> SysResult<Vec<String>> {
            let rd = match fs::read_dir(self.store_dir()) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
                Err(e) => return Err(io_err("read_dir approved", e)),
            };
            let mut out = vec![];
            for entry in rd {
                let entry = entry.map_err(|e| io_err("dir entry", e))?;
                if entry.path().join("run").is_file() {
                    if let Some(name) = entry.file_name().to_str().filter(|n| is_sha_hex(n)) {
                        out.push(name.to_string());
                    }
                }
            }
            out.sort();
            Ok(out)
        }
        fn remove_impl(&self, sha256_hex: &str) -> SysResult<()> {
            self.set_immutable(&self.bin_path(sha256_hex), false);
            match fs::remove_dir_all(self.store_dir().join(sha256_hex)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("remove approved", e)),
            }
            match fs::remove_file(self.launcher_path(sha256_hex)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(io_err("remove launcher", e)),
            }
        }
    }
    #[async_trait]
    impl ApprovedExecStore for RealApprovedExecStore {
        async fn inspect(&self, src_path: &str) -> SysResult<InspectResult> {
            self.inspect_impl(src_path)
        }
        async fn inspect_from_file(
            &self,
            src: &fs::File,
            _src_path: &str,
        ) -> SysResult<InspectResult> {
            self.inspect_from_file_impl(src)
        }
        async fn contains(&self, sha256_hex: &str) -> SysResult<bool> {
            self.contains_impl(sha256_hex)
        }
        async fn admit(
            &self,
            src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            self.admit_impl(src_path, expected_sha256, meta)
        }
        async fn admit_from_file(
            &self,
            src: &fs::File,
            _src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            self.admit_from(src, expected_sha256, meta, None)
        }
        fn ward_bin_path(&self, uid: u32, sha256_hex: &str) -> String {
            self.ward_bin(uid, sha256_hex)
                .to_string_lossy()
                .into_owned()
        }
        async fn contains_for(&self, uid: u32, sha256_hex: &str) -> SysResult<bool> {
            Ok(self.ward_bin(uid, sha256_hex).is_file())
        }
        async fn admit_for(
            &self,
            uid: u32,
            src: &fs::File,
            _src_path: &str,
            expected_sha256: &str,
            meta: &AdmitMeta,
        ) -> SysResult<()> {
            self.admit_from(src, expected_sha256, meta, Some(uid))
        }
        async fn launcher_for(&self, uid: u32, sha256_hex: &str, name: &str) -> SysResult<()> {
            self.launcher_for_impl(uid, sha256_hex, name)
        }
        async fn reassert(&self) -> SysResult<Vec<String>> {
            self.reassert_impl()
        }
        async fn list_owned(&self) -> SysResult<Vec<(Option<u32>, String)>> {
            self.list_owned_impl()
        }
        async fn withdraw(&self, owner: Option<u32>, sha256_hex: &str) -> SysResult<String> {
            self.withdraw_impl(owner, sha256_hex)
        }
        async fn launcher(&self, sha256_hex: &str, name: &str) -> SysResult<()> {
            self.launcher_impl(sha256_hex, name)
        }
        async fn list(&self) -> SysResult<Vec<String>> {
            self.list_impl()
        }
        async fn remove(&self, sha256_hex: &str) -> SysResult<()> {
            self.remove_impl(sha256_hex)
        }
    }
    // ---- the on-display lock-down (VT lock + lock screen) -----------------

    /// `VT_UNLOCKSWITCH` when switching is (re-)enabled, `VT_LOCKSWITCH` when it
    /// is disabled — the request the [`RealVtControl`] ioctl issues.
    /// Typed `libc::Ioctl` (c_ulong on glibc, c_int on bionic) so the crate
    /// cross-compiles for Android, where this VT code is never called.
    fn vt_request(enabled: bool) -> libc::Ioctl {
        const VT_LOCKSWITCH: libc::Ioctl = 0x560B;
        const VT_UNLOCKSWITCH: libc::Ioctl = 0x560C;
        if enabled {
            VT_UNLOCKSWITCH
        } else {
            VT_LOCKSWITCH
        }
    }

    /// Virtual-terminal switch lock. Disabling switching (`enabled=false`) issues
    /// `VT_LOCKSWITCH` so the child cannot `Ctrl+Alt+Fn` out from under the lock;
    /// re-enabling unlocks it. The mapping is unit-tested; the ioctl is VM-run.
    #[derive(Default)]
    pub struct RealVtControl;
    impl RealVtControl {
        fn console() -> SysResult<fs::File> {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/console")
                .or_else(|_| {
                    fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/tty0")
                })
                .map_err(|e| io_err("open console", e))
        }
        fn ioctl(&self, enabled: bool) -> SysResult<()> {
            use std::os::unix::io::AsRawFd as _;
            let f = Self::console()?;
            // SAFETY: a parameterless VT ioctl on a console fd we own.
            let rc = unsafe { libc::ioctl(f.as_raw_fd(), vt_request(enabled)) };
            if rc == 0 {
                Ok(())
            } else {
                Err(SysError::Io(format!(
                    "VT ioctl failed: {}",
                    std::io::Error::last_os_error()
                )))
            }
        }
        fn ioctl_activate(&self, vt: u32) -> SysResult<()> {
            use std::os::unix::io::AsRawFd as _;
            const VT_ACTIVATE: libc::Ioctl = 0x5606;
            let f = Self::console()?;
            // SAFETY: VT_ACTIVATE with the target VT number on a console fd we
            // own. Deliberately not VT_WAITACTIVE — never block the tick loop.
            let rc =
                unsafe { libc::ioctl(f.as_raw_fd(), VT_ACTIVATE, vt as std::os::raw::c_ulong) };
            if rc == 0 {
                Ok(())
            } else {
                Err(SysError::Io(format!(
                    "VT_ACTIVATE {vt} failed: {}",
                    std::io::Error::last_os_error()
                )))
            }
        }
    }
    #[async_trait]
    impl VtControl for RealVtControl {
        async fn set_vt_switching(&self, enabled: bool) -> SysResult<()> {
            self.ioctl(enabled)
        }
        async fn activate_vt(&self, vt: u32) -> SysResult<()> {
            self.ioctl_activate(vt)
        }
    }

    /// Shows/hides the undismissable lock by spawning + reaping the
    /// `charter-lock` X11 binary (the daemon runs as root; the lock targets the
    /// managed session's display). `show_lock` is idempotent — a still-running
    /// lock is left in place; `hide_lock` kills it (dropping the X connection
    /// releases the input grab). The binary path + display are env-overridable
    /// for the host. Compile-verified; the live spawn is VM-run.
    pub struct RealSessionControl {
        bin: String,
        display: String,
        child: Mutex<Option<std::process::Child>>,
    }
    impl Default for RealSessionControl {
        fn default() -> Self {
            Self {
                bin: std::env::var("CHARTER_LOCK_BIN")
                    .unwrap_or_else(|_| "/usr/bin/charter-lock".into()),
                display: std::env::var("CHARTER_DISPLAY").unwrap_or_else(|_| ":0".into()),
                child: Mutex::new(None),
            }
        }
    }
    impl RealSessionControl {
        /// True if a previously-spawned lock is still running.
        fn lock_alive(child: &mut Option<std::process::Child>) -> bool {
            match child {
                Some(c) => match c.try_wait() {
                    Ok(Some(_)) => false, // exited
                    Ok(None) => true,     // still up
                    Err(_) => false,
                },
                None => false,
            }
        }
    }
    #[async_trait]
    impl SessionControl for RealSessionControl {
        async fn show_lock(&self, title: &str, detail: &str) -> SysResult<()> {
            let mut guard = self.child.lock().expect("lock");
            if Self::lock_alive(&mut guard) {
                return Ok(()); // already locked
            }
            let mut cmd = Command::new(&self.bin);
            cmd.env("DISPLAY", &self.display)
                .env("CHARTER_LOCK_TITLE", title)
                .env("CHARTER_LOCK_DETAIL", detail);
            if let Ok(xauth) = std::env::var("CHARTER_XAUTHORITY") {
                cmd.env("XAUTHORITY", xauth);
            }
            let child = cmd.spawn().map_err(|e| io_err("spawn charter-lock", e))?;
            *guard = Some(child);
            Ok(())
        }
        async fn hide_lock(&self) -> SysResult<()> {
            let mut guard = self.child.lock().expect("lock");
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            Ok(())
        }
    }

    /// Firefox machine-policy writer. Writes the rendered `policies.json` to
    /// `<base>/policies.json` (production `/etc/firefox/policies/policies.json`)
    /// atomically, then (production only) re-asserts root-owned immutability so a
    /// child cannot delete or edit it. Machine policy is profile-independent and
    /// highest-precedence, so this cannot be escaped by resetting the profile.
    pub struct RealWebPolicyOps {
        base: PathBuf,
        harden: bool,
    }
    impl Default for RealWebPolicyOps {
        fn default() -> Self {
            Self {
                base: FIREFOX_POLICY_DIR.into(),
                harden: true,
            }
        }
    }
    impl RealWebPolicyOps {
        /// Test/override constructor: redirect the policy dir, skip immutability.
        pub fn with_base(base: impl Into<PathBuf>) -> Self {
            Self {
                base: base.into(),
                harden: false,
            }
        }
        fn path(&self) -> PathBuf {
            self.base.join("policies.json")
        }
        fn set_immutable(&self, immutable: bool) {
            if !self.harden {
                return;
            }
            let flag = if immutable { "+i" } else { "-i" };
            let _ = Command::new("chattr").arg(flag).arg(self.path()).status();
        }
        fn write_impl(&self, policies_json: &str) -> SysResult<()> {
            self.set_immutable(false); // unlock before overwrite (re-assert on drift)
            atomic_write(&self.path(), policies_json.as_bytes())?;
            self.set_immutable(true);
            Ok(())
        }
        fn clear_impl(&self) -> SysResult<()> {
            self.set_immutable(false);
            match fs::remove_file(self.path()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(io_err("remove policies", e)),
            }
        }
    }
    #[async_trait]
    impl WebPolicyOps for RealWebPolicyOps {
        async fn write_policies(&self, policies_json: &str) -> SysResult<()> {
            self.write_impl(policies_json)
        }
        async fn clear_policies(&self) -> SysResult<()> {
            self.clear_impl()
        }
    }
    /// DNS-layer plan writer. Durably persists the rendered plan to
    /// `<base>/plan.json` (production `/var/lib/charter/dns/plan.json`) so the
    /// privileged resolver applier (AdGuard Home reconfigure, `resolv.conf` pin,
    /// DNS/QUIC firewall) consumes a crash-consistent, idempotent state file.
    /// The live resolver/firewall application is the root-only, VM-verified half;
    /// this file-backed half is what runs and is verified headlessly.
    pub struct RealDnsFilterOps {
        base: PathBuf,
    }
    impl Default for RealDnsFilterOps {
        fn default() -> Self {
            Self {
                base: Path::new(CHARTER_BASE).join("dns"),
            }
        }
    }
    impl RealDnsFilterOps {
        /// Test/override constructor: redirect the DNS state dir.
        pub fn with_base(base: impl Into<PathBuf>) -> Self {
            Self { base: base.into() }
        }
        fn plan_path(&self) -> PathBuf {
            self.base.join("plan.json")
        }
        fn apply_impl(&self, plan_json: &str) -> SysResult<()> {
            atomic_write(&self.plan_path(), plan_json.as_bytes())
        }
        fn clear_impl(&self) -> SysResult<()> {
            match fs::remove_file(self.plan_path()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(io_err("remove dns plan", e)),
            }
        }
    }
    #[async_trait]
    impl DnsFilterOps for RealDnsFilterOps {
        async fn apply_plan(&self, plan_json: &str) -> SysResult<()> {
            self.apply_impl(plan_json)
        }
        async fn clear(&self) -> SysResult<()> {
            self.clear_impl()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::future::Future;
        use std::path::PathBuf;

        /// Drive a pure-sync `async_trait` future to completion with no runtime.
        /// The file-backed ports do only synchronous `std::fs` work, so the
        /// future is `Ready` on the first poll — a no-op waker suffices.
        fn block_on<F: Future>(fut: F) -> F::Output {
            use std::pin::pin;
            use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
            fn raw() -> RawWaker {
                fn nop(_: *const ()) {}
                fn clone(_: *const ()) -> RawWaker {
                    raw()
                }
                RawWaker::new(std::ptr::null(), &RawWakerVTable::new(clone, nop, nop, nop))
            }
            let waker = unsafe { Waker::from_raw(raw()) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
            }
        }

        fn tmp(name: &str) -> PathBuf {
            let p =
                std::env::temp_dir().join(format!("charter-effects-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            p
        }

        fn sha_hex(bytes: &[u8]) -> String {
            hex_bytes(&charter_crypto::sha256(bytes))
        }

        #[test]
        fn web_policy_writes_then_clears() {
            let base = tmp("web");
            let ops = RealWebPolicyOps::with_base(&base);
            let doc = r#"{"policies":{"DisableTelemetry":true}}"#;
            block_on(ops.write_policies(doc)).unwrap();
            let path = base.join("policies.json");
            assert_eq!(fs::read_to_string(&path).unwrap(), doc);
            // Idempotent re-write.
            block_on(ops.write_policies(doc)).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), doc);
            block_on(ops.clear_policies()).unwrap();
            assert!(!path.exists());
            // Clearing an absent file is a no-op.
            block_on(ops.clear_policies()).unwrap();
        }

        #[test]
        fn dns_filter_persists_plan_then_clears() {
            let base = tmp("dns");
            let ops = RealDnsFilterOps::with_base(&base);
            let plan = r#"{"mode":"allowlist","allowDomains":["kids.example"]}"#;
            block_on(ops.apply_plan(plan)).unwrap();
            let path = base.join("plan.json");
            assert_eq!(fs::read_to_string(&path).unwrap(), plan);
            block_on(ops.clear()).unwrap();
            assert!(!path.exists());
            block_on(ops.clear()).unwrap(); // no-op
        }

        #[test]
        fn approved_admit_relocates_and_rehashes() {
            let base = tmp("exec-admit");
            let ops = RealApprovedExecStore::with_base(&base);
            let src = base.join("src.bin");
            let bytes = b"#!/bin/sh\necho hi\n";
            fs::create_dir_all(&base).unwrap();
            fs::write(&src, bytes).unwrap();

            let inspect = block_on(ops.inspect(src.to_str().unwrap())).unwrap();
            assert_eq!(inspect.size, bytes.len() as u64);
            assert_eq!(inspect.sha256, sha_hex(bytes));

            assert!(!block_on(ops.contains(&inspect.sha256)).unwrap());
            let meta = AdmitMeta {
                name: "Hi".into(),
                size: inspect.size,
                origin: None,
            };
            block_on(ops.admit(src.to_str().unwrap(), &inspect.sha256, &meta)).unwrap();
            assert!(block_on(ops.contains(&inspect.sha256)).unwrap());
            // The stored bytes are the copied bytes, under the sha256 filename.
            let stored = base.join("approved").join(&inspect.sha256).join("run");
            assert_eq!(fs::read(&stored).unwrap(), bytes);
            assert_eq!(block_on(ops.list()).unwrap(), vec![inspect.sha256.clone()]);
        }

        /// 03-B8 (TOCTOU): `inspect_from_file` / `admit_from_file` read the
        /// descriptor they are handed and never the path. The proof is a source
        /// file that is *unlinked and replaced* after the open: the fd still
        /// refers to the original inode, so the hash and the stored bytes are
        /// the original bytes — which is exactly the guarantee the exec guard
        /// needs, since the ward may rewrite their own tree at any moment.
        #[test]
        fn inspect_and_admit_read_the_descriptor_not_the_path() {
            let base = tmp("exec-fd");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            let src = base.join("src.bin");
            let bytes = b"#!/bin/sh\necho original\n";
            fs::write(&src, bytes).unwrap();

            let open = fs::File::open(&src).unwrap();
            // The swap. Anything that re-opens by name from here on reads the
            // impostor; anything reading `open` reads the original.
            fs::remove_file(&src).unwrap();
            fs::write(&src, b"#!/bin/sh\necho swapped\n").unwrap();

            let inspect = block_on(ops.inspect_from_file(&open, src.to_str().unwrap())).unwrap();
            assert_eq!(inspect.size, bytes.len() as u64);
            assert_eq!(
                inspect.sha256,
                sha_hex(bytes),
                "the hash is of the opened inode, not of whatever now has that name"
            );

            let meta = AdmitMeta {
                name: "Original".into(),
                size: inspect.size,
                origin: None,
            };
            block_on(ops.admit_from_file(&open, src.to_str().unwrap(), &inspect.sha256, &meta))
                .unwrap();
            let stored = base.join("approved").join(&inspect.sha256).join("run");
            assert_eq!(
                fs::read(&stored).unwrap(),
                bytes,
                "the stored bytes are the opened inode's bytes"
            );
        }

        /// The fd is rewound before each pass, so one descriptor can be
        /// inspected and then admitted — which is how the request path and a
        /// same-session admit would use it.
        #[test]
        fn one_descriptor_survives_inspect_then_admit() {
            let base = tmp("exec-fd-twice");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            let src = base.join("twice.bin");
            let bytes = b"#!/bin/sh\necho twice\n";
            fs::write(&src, bytes).unwrap();
            let open = fs::File::open(&src).unwrap();

            let a = block_on(ops.inspect_from_file(&open, src.to_str().unwrap())).unwrap();
            let b = block_on(ops.inspect_from_file(&open, src.to_str().unwrap())).unwrap();
            assert_eq!(a.sha256, b.sha256);
            assert_eq!(b.size, bytes.len() as u64);
            assert_eq!(a.sha256, sha_hex(bytes));
        }

        /// A mismatch on the fd route stores nothing, exactly as on the path
        /// route.
        #[test]
        fn admit_from_file_stores_nothing_on_a_hash_mismatch() {
            let base = tmp("exec-fd-mismatch");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            let src = base.join("m.bin");
            fs::write(&src, b"real\n").unwrap();
            let open = fs::File::open(&src).unwrap();
            let wrong = sha_hex(b"not these bytes\n");
            let meta = AdmitMeta {
                name: "M".into(),
                size: 5,
                origin: None,
            };
            let err = block_on(ops.admit_from_file(&open, src.to_str().unwrap(), &wrong, &meta));
            assert!(matches!(err, Err(SysError::Conflict(_))), "{err:?}");
            assert!(!block_on(ops.contains(&wrong)).unwrap());
            assert!(block_on(ops.list()).unwrap().is_empty());
        }

        // ---- B6: the candidate is streamed, and bounded ------------------

        #[test]
        fn a_candidate_over_the_ceiling_is_refused_without_being_read() {
            // The attack: `fallocate -l 64G ~/big.bin && charter run ~/big.bin`.
            // Every confused-deputy guard passes (regular file, own home,
            // readable) and root charterd used to allocate the lot on the
            // REQUEST path, before any guardian approval. A sparse `set_len`
            // file is the same inode to `stat` and costs no disk here.
            let base = tmp("exec-huge");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            let src = base.join("huge.bin");
            let f = fs::File::create(&src).unwrap();
            f.set_len(MAX_CANDIDATE_BYTES + 1).unwrap();
            drop(f);
            assert_eq!(
                fs::metadata(&src).unwrap().len(),
                MAX_CANDIDATE_BYTES + 1,
                "the sparse file really is over the ceiling"
            );

            let err = block_on(ops.inspect(src.to_str().unwrap())).unwrap_err();
            assert!(
                matches!(&err, SysError::Unsupported(m) if m.contains("over the")),
                "inspect: {err:?}"
            );
            let meta = AdmitMeta {
                name: "Huge".into(),
                size: MAX_CANDIDATE_BYTES + 1,
                origin: None,
            };
            let err =
                block_on(ops.admit(src.to_str().unwrap(), &"aa".repeat(32), &meta)).unwrap_err();
            assert!(
                matches!(&err, SysError::Unsupported(m) if m.contains("over the")),
                "admit: {err:?}"
            );
            // And nothing was staged or stored on the way out.
            assert!(block_on(ops.list()).unwrap().is_empty());
            let staged: Vec<_> = fs::read_dir(base.join("approved"))
                .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
                .unwrap_or_default();
            assert!(staged.is_empty(), "staging left behind: {staged:?}");

            // Exactly at the ceiling is allowed through the open+fstat guard
            // (the boundary, checked directly — actually streaming 512 MiB of
            // holes would only be measuring the page cache).
            let ok = base.join("ok.bin");
            let f = fs::File::create(&ok).unwrap();
            f.set_len(MAX_CANDIDATE_BYTES).unwrap();
            drop(f);
            assert_eq!(
                candidate_size_fd(&open_candidate(&ok).unwrap()).unwrap(),
                MAX_CANDIDATE_BYTES
            );
            assert!(open_candidate(&src).is_err(), "one byte over is refused");
        }

        /// The BLOCKER this shape exists for: a FIFO where a candidate binary
        /// is named. `fs::metadata` follows the name, reports `len == 0` and
        /// waves it past every ceiling; the `File::open` that used to follow
        /// then blocks until a writer appears — which, inside a synchronous
        /// `admit` called from the async tick, is the enforcer parked until
        /// `WatchdogSec` kills it and `ExecStopPost --thaw-all` unfreezes every
        /// child. The open must RETURN, and it must return a refusal.
        #[test]
        fn a_fifo_candidate_is_refused_instead_of_blocking_forever() {
            let base = tmp("exec-fifo");
            fs::create_dir_all(&base).unwrap();
            let fifo = base.join("candidate");
            let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: an ordinary `mkfifo(3)` on a path inside our own temp dir.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");

            // No writer exists and none ever will; without O_NONBLOCK this
            // call never comes back and the test times out instead of failing.
            let err = open_candidate(&fifo).expect_err("a FIFO is not a candidate");
            assert!(
                matches!(&err, SysError::Unsupported(m) if m.contains("regular file")),
                "{err:?}"
            );

            // And through the public surface, which is where the tick calls it.
            let ops = RealApprovedExecStore::with_base(&base);
            let meta = AdmitMeta {
                name: "Fifo".into(),
                size: 0,
                origin: None,
            };
            assert!(block_on(ops.inspect(fifo.to_str().unwrap())).is_err());
            assert!(
                block_on(ops.admit(fifo.to_str().unwrap(), &"aa".repeat(32), &meta)).is_err(),
                "admit must refuse a FIFO, not wait on one"
            );
            let _ = fs::remove_dir_all(&base);
        }

        /// A directory named as a candidate opens fine and is refused by the
        /// `fstat`, not by a read error half way through.
        #[test]
        fn a_directory_candidate_is_refused_by_the_fstat() {
            let base = tmp("exec-dir-candidate");
            let dir = base.join("notabinary");
            fs::create_dir_all(&dir).unwrap();
            let err = open_candidate(&dir).expect_err("a directory is not a candidate");
            assert!(
                matches!(&err, SysError::Unsupported(m) if m.contains("regular file")),
                "{err:?}"
            );
            let _ = fs::remove_dir_all(&base);
        }

        #[test]
        fn the_streamed_hash_equals_the_old_whole_read_hash() {
            // The fix must not change the identity of anything already stored:
            // a chunked sha256 is byte-for-byte the single-shot one, including
            // across a chunk boundary and for an empty file.
            let base = tmp("exec-stream-hash");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            for (name, bytes) in [
                ("empty", Vec::new()),
                ("tiny", b"#!/bin/sh\necho hi\n".to_vec()),
                // Straddles the 64 KiB buffer: more than one `update` call.
                (
                    "multi",
                    (0..(CANDIDATE_CHUNK_BYTES * 2 + 7))
                        .map(|i| i as u8)
                        .collect(),
                ),
            ] {
                let src = base.join(name);
                fs::write(&src, &bytes).unwrap();
                let got = block_on(ops.inspect(src.to_str().unwrap())).unwrap();
                assert_eq!(got.sha256, sha_hex(&bytes), "{name}: hash");
                assert_eq!(got.size, bytes.len() as u64, "{name}: size");
            }
        }

        #[test]
        fn a_streamed_admit_stores_the_exact_bytes_across_chunks() {
            let base = tmp("exec-stream-admit");
            let ops = RealApprovedExecStore::with_base(&base);
            fs::create_dir_all(&base).unwrap();
            let bytes: Vec<u8> = (0..(CANDIDATE_CHUNK_BYTES * 3 + 11))
                .map(|i| (i % 251) as u8)
                .collect();
            let src = base.join("big.bin");
            fs::write(&src, &bytes).unwrap();
            let inspect = block_on(ops.inspect(src.to_str().unwrap())).unwrap();
            let meta = AdmitMeta {
                name: "Big".into(),
                size: inspect.size,
                origin: None,
            };
            block_on(ops.admit(src.to_str().unwrap(), &inspect.sha256, &meta)).unwrap();
            let stored = base.join("approved").join(&inspect.sha256).join("run");
            assert_eq!(fs::read(&stored).unwrap(), bytes);
            // No staging file survives a success either.
            let leftovers: Vec<_> = fs::read_dir(base.join("approved"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".admit-"))
                .collect();
            assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
        }

        #[test]
        fn approved_admit_rejects_hash_mismatch_and_stores_nothing() {
            let base = tmp("exec-toctou");
            let ops = RealApprovedExecStore::with_base(&base);
            let src = base.join("src.bin");
            fs::create_dir_all(&base).unwrap();
            fs::write(&src, b"original").unwrap();
            let expected = sha_hex(b"original");
            // Source is swapped after the hash was taken (TOCTOU attempt).
            fs::write(&src, b"swapped-payload").unwrap();
            let meta = AdmitMeta {
                name: "X".into(),
                size: 8,
                origin: None,
            };
            let err = block_on(ops.admit(src.to_str().unwrap(), &expected, &meta)).unwrap_err();
            assert!(matches!(err, SysError::Conflict(_)));
            // Nothing was stored on mismatch.
            assert!(!block_on(ops.contains(&expected)).unwrap());
            assert!(block_on(ops.list()).unwrap().is_empty());
        }

        #[test]
        fn approved_admit_rejects_bad_display_name() {
            let base = tmp("exec-name");
            let ops = RealApprovedExecStore::with_base(&base);
            let src = base.join("src.bin");
            fs::create_dir_all(&base).unwrap();
            fs::write(&src, b"payload").unwrap();
            let sha = sha_hex(b"payload");
            let meta = AdmitMeta {
                name: "../escape".into(), // path-traversal name
                size: 7,
                origin: None,
            };
            let err = block_on(ops.admit(src.to_str().unwrap(), &sha, &meta)).unwrap_err();
            assert!(matches!(err, SysError::Conflict(_)));
            assert!(!block_on(ops.contains(&sha)).unwrap());
        }

        #[test]
        fn approved_admit_missing_source_is_not_found() {
            let base = tmp("exec-missing");
            let ops = RealApprovedExecStore::with_base(&base);
            let meta = AdmitMeta {
                name: "X".into(),
                size: 0,
                origin: None,
            };
            let err = block_on(ops.admit(base.join("nope").to_str().unwrap(), "deadbeef", &meta))
                .unwrap_err();
            assert!(matches!(err, SysError::NotFound));
        }

        /// An approved program must be runnable by the ward, who is not its
        /// owner: the store traversable, the entry and binary readable and
        /// executable by others, and none of it writable by them.
        #[test]
        fn a_hardened_store_is_runnable_by_another_uid() {
            use std::os::unix::fs::PermissionsExt as _;
            let base = tmp("exec-hardened");
            let ops = RealApprovedExecStore::with_base_hardened(&base);
            let src = base.join("src.sh");
            fs::create_dir_all(&base).unwrap();
            let script = b"#!/bin/sh\necho approved-ok\n";
            fs::write(&src, script).unwrap();
            let sha = sha_hex(script);
            let meta = AdmitMeta {
                name: "Game".into(),
                size: script.len() as u64,
                origin: None,
            };
            block_on(ops.admit(src.to_str().unwrap(), &sha, &meta)).unwrap();
            let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            let store = base.join("approved");
            let entry = store.join(&sha);
            let run = entry.join("run");
            assert_eq!(mode(&store), 0o711, "traversable, not listable");
            assert_eq!(mode(&entry), 0o755);
            assert_eq!(mode(&run), 0o755);
            // Another uid: execute on every directory, read+execute on the
            // binary, write on none.
            assert_eq!(mode(&store) & 0o007, 0o001);
            assert_eq!(mode(&entry) & 0o007, 0o005);
            assert_eq!(mode(&run) & 0o007, 0o005);
            // And it really runs, as whoever this test runs as; as root,
            // also as an unprivileged account.
            let out = Command::new(&run).output().unwrap();
            assert_eq!(out.stdout, b"approved-ok\n");
            if unsafe { libc::geteuid() } == 0 {
                let out = Command::new("runuser")
                    .args(["-u", "nobody", "--"])
                    .arg(&run)
                    .output()
                    .unwrap();
                assert_eq!(out.stdout, b"approved-ok\n");
            }
            block_on(ops.remove(&sha)).unwrap();
            let _ = fs::remove_dir_all(&base);
        }

        #[test]
        fn approved_launcher_then_remove() {
            let base = tmp("exec-launch");
            let ops = RealApprovedExecStore::with_base(&base);
            let src = base.join("src.bin");
            fs::create_dir_all(&base).unwrap();
            fs::write(&src, b"game").unwrap();
            let sha = sha_hex(b"game");
            let meta = AdmitMeta {
                name: "SuperTuxKart".into(),
                size: 4,
                origin: None,
            };
            block_on(ops.admit(src.to_str().unwrap(), &sha, &meta)).unwrap();
            block_on(ops.launcher(&sha, "SuperTuxKart")).unwrap();

            let desktop = base
                .join("applications")
                .join(format!("charter-approved-{sha}.desktop"));
            let body = fs::read_to_string(&desktop).unwrap();
            assert!(body.contains("Name=SuperTuxKart"));
            // Exec= points at the stored sha256 path, never the display name.
            let stored = base.join("approved").join(&sha).join("run");
            assert!(body.contains(&format!("Exec={}", stored.display())));

            block_on(ops.remove(&sha)).unwrap();
            assert!(!block_on(ops.contains(&sha)).unwrap());
            assert!(!desktop.exists());
            block_on(ops.remove(&sha)).unwrap(); // no-op
        }

        /// One ward's approval is theirs alone: kept under `approved/<uid>/`,
        /// which only that ward may traverse (an ACL, not their group), with
        /// a launcher no other account's menu shows.
        #[test]
        fn an_approval_is_kept_for_its_ward_alone() {
            use std::os::unix::fs::PermissionsExt as _;
            let base = tmp("exec-ward");
            let ops = RealApprovedExecStore::with_base_hardened(&base);
            fs::create_dir_all(&base).unwrap();
            let script = b"#!/bin/sh\necho ward-ok\n";
            let src = base.join("src.sh");
            fs::write(&src, script).unwrap();
            let sha = sha_hex(script);
            let meta = AdmitMeta {
                name: "Game".into(),
                size: script.len() as u64,
                origin: None,
            };
            // The ward is this test's own uid, so the copy can be run here.
            let uid = unsafe { libc::geteuid() };
            let file = fs::File::open(&src).unwrap();
            match block_on(ops.admit_for(uid, &file, "src.sh", &sha, &meta)) {
                Err(SysError::Io(m)) if m.contains("ACL") => {
                    eprintln!("skipped: no ACLs on the temp filesystem ({m})");
                    let _ = fs::remove_dir_all(&base);
                    return;
                }
                r => r.unwrap(),
            }
            assert!(block_on(ops.contains_for(uid, &sha)).unwrap());
            assert!(!block_on(ops.contains_for(uid + 1, &sha)).unwrap());
            assert!(!block_on(ops.contains(&sha)).unwrap(), "not shared");
            let ward = base.join("approved").join(uid.to_string());
            let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            // Group bits show the ACL mask: --x; others nothing.
            assert_eq!(mode(&ward), 0o710);
            let mut buf = vec![0u8; 128];
            let c = std::ffi::CString::new(ward.to_str().unwrap()).unwrap();
            let n = unsafe {
                libc::getxattr(
                    c.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            assert!(n > 0);
            buf.truncate(n as usize);
            assert_eq!(buf, ward_acl_xattr(uid));
            let run = PathBuf::from(ops.ward_bin_path(uid, &sha));
            assert_eq!(run, ward.join(&sha).join("run"));
            assert_eq!(Command::new(&run).output().unwrap().stdout, b"ward-ok\n");

            block_on(ops.launcher_for(uid, &sha, "Game")).unwrap();
            let desktop = base
                .join("applications")
                .join(format!("charter-approved-{uid}-{sha}.desktop"));
            let body = fs::read_to_string(&desktop).unwrap();
            assert!(body.contains(&format!("TryExec={}", run.display())));
            assert_eq!(
                block_on(ops.list_owned()).unwrap(),
                vec![(Some(uid), sha.clone())]
            );

            // Withdrawn: the copy and its launcher go; the path is returned
            // for its trust to be withdrawn too.
            let gone = block_on(ops.withdraw(Some(uid), &sha)).unwrap();
            assert_eq!(gone, run.to_string_lossy());
            assert!(!run.exists());
            assert!(!desktop.exists());
            assert!(block_on(ops.list_owned()).unwrap().is_empty());
            let _ = fs::remove_dir_all(&base);
        }

        /// An approval from before this upgrade (0500, store 0700) is made
        /// runnable again at start, and reported as shared, left in place.
        #[test]
        fn reassert_repairs_an_older_store_and_reports_shared_entries() {
            use std::os::unix::fs::PermissionsExt as _;
            let base = tmp("exec-reassert");
            let store = base.join("approved");
            let sha = sha_hex(b"old");
            let entry = store.join(&sha);
            fs::create_dir_all(&entry).unwrap();
            fs::write(entry.join("run"), b"old").unwrap();
            let set = |p: &std::path::Path, m: u32| {
                fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap()
            };
            set(&entry.join("run"), 0o500);
            set(&entry, 0o700);
            set(&store, 0o700);
            let ops = RealApprovedExecStore::with_base_hardened(&base);
            assert_eq!(block_on(ops.reassert()).unwrap(), vec![sha.clone()]);
            let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store), 0o711);
            assert_eq!(mode(&entry), 0o755);
            assert_eq!(mode(&entry.join("run")), 0o755);
            assert_eq!(
                block_on(ops.list_owned()).unwrap(),
                vec![(None, sha.clone())]
            );
            block_on(ops.withdraw(None, &sha)).unwrap();
            assert!(!entry.exists());
            let _ = fs::remove_dir_all(&base);
        }

        // ---- OS-query ports: pure cores ----------------------------------

        const PROC_MOUNTS: &str = "\
tmpfs /tmp tmpfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/sda1 /home ext4 rw,relatime 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev 0 0
overlay /home ext4 rw,nosuid,nodev,noexec 0 0";

        #[test]
        fn mount_options_parses_and_takes_last_for_overmount() {
            // /tmp is hardened.
            let opts = parse_mount_options(PROC_MOUNTS, "/tmp").unwrap();
            assert!(opts.contains(&"noexec".to_string()));
            assert!(opts.contains(&"nosuid".to_string()));
            assert!(opts.contains(&"nodev".to_string()));
            // /home appears twice; the LAST (effective) mount wins.
            let home = parse_mount_options(PROC_MOUNTS, "/home").unwrap();
            assert!(home.contains(&"noexec".to_string()));
            // An unmounted target is absent.
            assert!(parse_mount_options(PROC_MOUNTS, "/nope").is_none());
        }

        const ETC_GROUP: &str = "\
root:x:0:
sudo:x:27:alice
adm:x:4:syslog,alice
lpadmin:x:120:
charter-managed:x:990:kid";

        #[test]
        fn admin_group_membership_from_group_file() {
            assert!(user_in_admin_group(ETC_GROUP, "alice", ADMIN_GROUPS));
            // The managed kid is in no admin group (charter-setup removed them).
            assert!(!user_in_admin_group(ETC_GROUP, "kid", ADMIN_GROUPS));
            assert!(!user_in_admin_group(ETC_GROUP, "nobody", ADMIN_GROUPS));
        }

        #[test]
        fn systemctl_is_active_interpretation() {
            assert!(interpret_is_active("active\n"));
            assert!(!interpret_is_active("inactive\n"));
            assert!(!interpret_is_active("failed"));
            assert!(!interpret_is_active("activating"));
        }

        #[test]
        fn polkit_rules_present_checks_the_file() {
            let dir = tmp("polkit");
            fs::create_dir_all(&dir).unwrap();
            let rules = dir.join("49-charter.rules");
            let ops = RealPolkitOps::with_path(&rules);
            assert!(!block_on(ops.rules_present()).unwrap());
            fs::write(&rules, "// charter polkit rules").unwrap();
            assert!(block_on(ops.rules_present()).unwrap());
        }

        // ---- shell-out / sysfs enactor ports -----------------------------

        fn argv(v: &[&str]) -> Vec<String> {
            v.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn cgroup_freeze_writes_one_then_zero() {
            let root = tmp("cgroup");
            let slice = root.join("user.slice/app.slice");
            fs::create_dir_all(&slice).unwrap();
            fs::write(slice.join("cgroup.freeze"), "0").unwrap();
            let fz = RealCgroupFreezer::with_root(&root);
            block_on(fz.freeze("user.slice/app.slice")).unwrap();
            assert_eq!(
                fs::read_to_string(slice.join("cgroup.freeze")).unwrap(),
                "1"
            );
            block_on(fz.thaw("user.slice/app.slice")).unwrap();
            assert_eq!(
                fs::read_to_string(slice.join("cgroup.freeze")).unwrap(),
                "0"
            );
        }

        #[test]
        fn cgroup_exists_tracks_the_slice_appearing() {
            // Models a managed child who is not logged in yet: the slice (hence
            // cgroup.freeze) does not exist, then appears when they log in. The
            // enforcement loop reconciles off this so a freeze is never lost.
            let root = tmp("cgroup-exists");
            let fz = RealCgroupFreezer::with_root(&root);
            let target = "user.slice/user-1002.slice";
            assert!(
                !block_on(fz.exists(target)),
                "absent slice must not report as existing"
            );
            let slice = root.join(target);
            fs::create_dir_all(&slice).unwrap();
            fs::write(slice.join("cgroup.freeze"), "0").unwrap();
            assert!(
                block_on(fz.exists(target)),
                "slice present once the session exists"
            );
        }

        #[test]
        fn fapolicyd_trust_argv_and_path_are_args_array() {
            assert_eq!(
                approved_bin_path("abcd"),
                "/var/lib/charter/approved/abcd/run"
            );
            assert_eq!(
                trust_add_argv("/var/lib/charter/approved/abcd/run"),
                argv(&[
                    "--file",
                    "add",
                    "/var/lib/charter/approved/abcd/run",
                    "--trust-file",
                    "charter"
                ])
            );
        }

        #[test]
        fn fapolicyd_trust_db_membership() {
            let dump =
                "1 /usr/bin/bash 1234 abcd...\n1 /var/lib/charter/approved/abcd/run 10 ef..\n";
            assert!(trust_db_contains(
                dump,
                "/var/lib/charter/approved/abcd/run"
            ));
            assert!(!trust_db_contains(dump, "/var/lib/charter/approved/zz/run"));
        }

        #[test]
        fn fapolicyd_denial_path_extraction() {
            let line = "rule=9 dec=deny_audit perm=execute path=/home/kid/evil.AppImage ftype=x";
            assert_eq!(
                parse_denial_path(line).as_deref(),
                Some("/home/kid/evil.AppImage")
            );
            assert_eq!(parse_denial_path("nothing here"), None);
        }

        #[test]
        fn last_denial_takes_the_newest_deny_from_journal_lines() {
            let journal = "Loaded 27 rules\n\
                rule=12 dec=deny_log perm=execute auid=1001 pid=7 exe=/usr/bin/bash : path=/srv/kid/a ftype=application/x-executable trust=0\n\
                rule=3 dec=allow perm=execute auid=1001 pid=8 exe=/usr/bin/bash : path=/usr/bin/ls ftype=application/x-executable trust=0\n\
                rule=12 dec=deny_log perm=execute auid=1001 pid=9 exe=/usr/bin/bash : path=/srv/kid/b ftype=application/x-executable trust=0\n";
            assert_eq!(last_denial(journal).as_deref(), Some("/srv/kid/b"));
            assert_eq!(last_denial("Loaded 27 rules\n"), None);
        }

        #[test]
        fn flatpak_install_argv_is_noninteractive_system_scope() {
            assert_eq!(
                flatpak_install_argv("org.kde.kdenlive"),
                argv(&[
                    "install",
                    "--system",
                    "--noninteractive",
                    "--assumeyes",
                    "flathub",
                    "org.kde.kdenlive"
                ])
            );
        }

        #[test]
        fn flatpak_installed_list_parse() {
            let out = "org.kde.kdenlive\norg.mozilla.firefox\n\n";
            let refs = parse_installed_refs(out);
            assert!(refs.contains(&"org.kde.kdenlive".to_string()));
            assert!(!refs.contains(&"com.evil.app".to_string()));
            assert_eq!(refs.len(), 2); // blank line skipped
        }

        #[test]
        fn vt_request_locks_when_switching_disabled() {
            // disabling switching -> VT_LOCKSWITCH; enabling -> VT_UNLOCKSWITCH.
            assert_eq!(vt_request(false), 0x560B);
            assert_eq!(vt_request(true), 0x560C);
        }
    }
}

#[cfg(feature = "real-os")]
pub use real::{
    RealAccountOps, RealApprovedExecStore, RealCgroupFreezer, RealDenialWatch, RealDnsFilterOps,
    RealExecGate, RealFlatpakOps, RealMountOps, RealPolkitOps, RealSessionControl,
    RealSystemctlOps, RealTrustDb, RealVtControl, RealWebPolicyOps,
};

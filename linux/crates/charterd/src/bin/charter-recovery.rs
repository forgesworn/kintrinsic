//! `charter-recovery` — the admin escape hatch so a parent can never brick the
//! family machine. Pause/resume/disable enforcement, and `--thaw-all` (used by
//! the unit's ExecStopPost + the Disable action) to unfreeze everything.
//!
//! **Security (admin-only, three independent layers):** (1) the menu launcher is
//! pkexec'd and `49-charter.rules` denies `org.freedesktop.policykit.exec` to the
//! `charter-managed` group; (2) pkexec needs an admin password the child doesn't
//! have; (3) **authoritative:** this binary refuses unless its effective uid is 0
//! — and the managed child is structurally never root (sudo stripped). So even a
//! direct `charter-recovery --thaw-all` by the child is a guaranteed no-op,
//! independent of the polkit file being correct. A managed-child pkexec caller is
//! additionally refused by name (belt-and-suspenders audit).
//!
//! `--retract-web-policy` (root only; run by the package's prerm on removal)
//! takes back the machine-wide browser and DNS restrictions charterd wrote, so
//! uninstalling does not leave every account's Firefox restricted. It removes
//! only files that still carry Kintrinsic's own fingerprint: an administrator's
//! replacement is left alone.
//!
//! Real-gated (uses the live cgroup/VT ports); the mock build is a stub so the
//! headless gate stays green.

/// Retraction of the files charterd wrote for web content. The fingerprints
/// mirror `charterd::web_content` (`firefox_policies_is_ours`,
/// `dns_plan_is_ours`), which keeps them private; keep the two in step.
#[cfg_attr(not(feature = "real"), allow(dead_code))]
mod retract {
    use std::path::{Path, PathBuf};

    const MARKER_KEY: &str = "_kintrinsic";
    const LEGACY_DNS_HEADER: &str =
        "// kintrinsic-managed: charterd owns this file, do not edit it by hand";

    pub struct Paths {
        pub policies: PathBuf,
        pub dns_plan: PathBuf,
        pub marker: PathBuf,
    }

    impl Paths {
        /// Same locations and overrides the daemon uses.
        pub fn from_env() -> Self {
            let var =
                |k: &str, d: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| d.into()));
            Paths {
                policies: var(
                    "CHARTER_FIREFOX_POLICIES",
                    "/etc/firefox/policies/policies.json",
                ),
                dns_plan: var("CHARTER_DNS_PLAN", "/var/lib/charter/dns/plan.json"),
                marker: var("CHARTER_WEB_MARKER", "/var/lib/charter/web-policy.applied"),
            }
        }
    }

    pub fn policies_is_ours(content: &str) -> bool {
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(content) else {
            return false;
        };
        let Some(policies) = doc.get("policies") else {
            return false;
        };
        if policies
            .get(MARKER_KEY)
            .and_then(|k| k.get("managed"))
            .and_then(|m| m.as_bool())
            == Some(true)
        {
            return true;
        }
        let b = |k: &str| policies.get(k) == Some(&serde_json::Value::Bool(true));
        let doh = |k: &str, v: bool| {
            policies.get("DNSOverHTTPS").and_then(|d| d.get(k)) == Some(&serde_json::Value::Bool(v))
        };
        b("BlockAboutConfig")
            && b("DisablePrivateBrowsing")
            && b("DisableDeveloperTools")
            && b("DisableSafeMode")
            && b("DisableTelemetry")
            && b("DisableFirefoxStudies")
            && b("DisableEncryptedClientHello")
            && doh("Enabled", false)
            && doh("Locked", true)
    }

    pub fn dns_plan_is_ours(content: &str) -> bool {
        if content.starts_with(LEGACY_DNS_HEADER) {
            return true;
        }
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(content) else {
            return false;
        };
        let Some(obj) = doc.as_object() else {
            return false;
        };
        if obj
            .get(MARKER_KEY)
            .and_then(|k| k.get("managed"))
            .and_then(|m| m.as_bool())
            == Some(true)
        {
            return true;
        }
        [
            "mode",
            "allowDomains",
            "blockDomains",
            "blockCategories",
            "allowExceptions",
            "safeSearch",
            "youtubeRestrict",
            "rewrites",
        ]
        .iter()
        .all(|k| obj.contains_key(*k))
    }

    /// What a retraction did, for the log line.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Outcome {
        pub removed: Vec<PathBuf>,
        pub left_alone: Vec<PathBuf>,
        pub failed: Vec<PathBuf>,
    }

    /// Remove each of our two documents only if its CURRENT content is ours.
    /// `unlock` drops the immutable flag first (the production writer sets it).
    /// The durable marker goes only when nothing of ours is left behind.
    pub fn run(paths: &Paths, unlock: &dyn Fn(&Path)) -> Outcome {
        let mut out = Outcome::default();
        for (path, is_ours) in [
            (&paths.policies, policies_is_ours as fn(&str) -> bool),
            (&paths.dns_plan, dns_plan_is_ours as fn(&str) -> bool),
        ] {
            let Ok(content) = std::fs::read_to_string(path) else {
                continue; // missing or unreadable: nothing of ours to clear
            };
            if !is_ours(&content) {
                out.left_alone.push(path.clone());
                continue;
            }
            unlock(path);
            match std::fs::remove_file(path) {
                Ok(()) => out.removed.push(path.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => out.failed.push(path.clone()),
            }
        }
        if out.failed.is_empty() {
            let _ = std::fs::remove_file(&paths.marker);
        }
        out
    }
}

#[cfg(feature = "real")]
fn main() {
    use std::process::Command;

    // (1) AUTHORITATIVE identity gate: root only. The child is never root.
    if effective_uid() != Some(0) {
        eprintln!("charter-recovery: must run as the administrator (use the menu).");
        std::process::exit(1);
    }

    let thaw_only = std::env::args().any(|a| a == "--thaw-all");

    if std::env::args().any(|a| a == "--retract-web-policy") {
        let out = retract::run(&retract::Paths::from_env(), &|p| {
            // The production writer makes the policy immutable; best effort.
            let _ = Command::new("chattr").arg("-i").arg(p).status();
        });
        for p in &out.removed {
            eprintln!("charter-recovery: removed {}", p.display());
        }
        for p in &out.left_alone {
            eprintln!(
                "charter-recovery: left {} alone (not written by Kintrinsic)",
                p.display()
            );
        }
        for p in &out.failed {
            eprintln!("charter-recovery: could not remove {}", p.display());
        }
        std::process::exit(if out.failed.is_empty() { 0 } else { 1 });
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("charter-recovery: tokio runtime");

    if thaw_only {
        rt.block_on(thaw_everything());
        return;
    }

    // (3) belt-and-suspenders: refuse a managed-child pkexec caller by name.
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let pkexec_uid = std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|s| s.parse().ok());
    if charterd::managed_guard::caller_is_managed_child(&passwd, &group, pkexec_uid) {
        let _ = zenity(&[
            "--error",
            "--title=Kintrinsic — Recovery",
            "--text=Recovery is for the computer's administrator only.",
        ]);
        eprintln!("charter-recovery: refused — caller is a managed child (uid {pkexec_uid:?})");
        std::process::exit(1);
    }

    // Menu.
    let choice = match zenity(&[
        "--list",
        "--title=Kintrinsic — Recovery",
        "--text=Kintrinsic is enforcing limits on this computer. What would you like to do?",
        "--column=Action",
        "--hide-header",
        "Pause — unfreeze now, keep the settings",
        "Resume — start enforcing limits again",
        "Turn Kintrinsic off completely",
    ]) {
        Some(out) if !out.is_empty() => out,
        _ => return, // cancelled
    };

    if choice.starts_with("Pause") {
        if let Some(dir) = std::path::Path::new(&pause_flag()).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::write(pause_flag(), b"paused\n") {
            Ok(()) => {
                rt.block_on(thaw_everything());
                notify("--info", "Kintrinsic is paused — the computer is usable now. Open Recovery again to resume.");
            }
            Err(e) => notify("--error", &format!("Could not pause: {e}")),
        }
    } else if choice.starts_with("Resume") {
        let _ = std::fs::remove_file(pause_flag());
        notify("--info", "Kintrinsic is enforcing limits again.");
    } else if choice.starts_with("Turn Kintrinsic off") {
        let confirm = zenity(&[
            "--question",
            "--title=Kintrinsic — Recovery",
            "--text=Turn Kintrinsic off completely? Limits stop until you re-enable it from Kintrinsic Setup.",
        ]);
        if confirm.is_some() {
            let _ = Command::new("systemctl")
                .args(["disable", "--now", "charterd"])
                .status();
            rt.block_on(thaw_everything());
            notify(
                "--info",
                "Kintrinsic is turned off. Re-enable it from Kintrinsic Setup.",
            );
        }
    }
}

/// The recovery pause flag (matches `runtime::pause_flag_path`).
#[cfg(feature = "real")]
fn pause_flag() -> String {
    std::env::var("CHARTER_PAUSE_FLAG").unwrap_or_else(|_| "/run/charter/paused".into())
}

/// Effective uid from `/proc/self/status` (`Uid: real eff saved fs`). `None` =
/// couldn't determine → the caller treats it as non-root (fail-closed).
#[cfg(feature = "real")]
fn effective_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line.split_whitespace().nth(2)?.parse().ok()
}

/// Thaw every managed child's app.slice, re-enable VT switching, kill the lock —
/// the box becomes usable. Reuses the same ports + roster the daemon enforces with.
#[cfg(feature = "real")]
async fn thaw_everything() {
    use charter_schedule::is_valid_freeze_target;
    use charter_sys::effects::{CgroupFreezer, RealCgroupFreezer, RealVtControl, VtControl};
    use charterd::enforcer_runtime::managed_freeze_target;
    use charterd::managed_guard::ManagedRoster;

    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let roster = ManagedRoster::from_system(&passwd, &group);
    let freezer = RealCgroupFreezer::default();
    for uid in roster.uids() {
        let slice = managed_freeze_target(uid);
        if is_valid_freeze_target(&slice) {
            let _ = freezer.thaw(&slice).await;
        }
    }
    let _ = RealVtControl.set_vt_switching(true).await;
    let _ = std::process::Command::new("pkill")
        .args(["-x", "charter-lock"])
        .status();
}

#[cfg(feature = "real")]
fn zenity(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("zenity")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(feature = "real")]
fn notify(flag: &str, text: &str) {
    let _ = zenity(&[
        flag,
        "--title=Kintrinsic — Recovery",
        &format!("--text={text}"),
    ]);
}

#[cfg(not(feature = "real"))]
fn main() {
    eprintln!("charter-recovery: the recovery effects (thaw/VT/disable) bind on a provisioned host built with --features real; this is the mock skeleton.");
}

#[cfg(test)]
mod tests {
    use super::retract::{self, Paths};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    fn fixture() -> (PathBuf, Paths) {
        let dir = std::env::temp_dir().join(format!(
            "charter-recovery-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths {
            policies: dir.join("policies.json"),
            dns_plan: dir.join("plan.json"),
            marker: dir.join("web-policy.applied"),
        };
        (dir, paths)
    }

    const OURS: &str =
        r#"{"policies":{"WebsiteFilter":{"Block":["<all_urls>"]},"_kintrinsic":{"managed":true}}}"#;

    #[test]
    fn restrictive_and_paused_policies_of_ours_are_removed() {
        for body in [
            OURS,
            // A paused clause renders the all-blocking lock; same fingerprint.
            r#"{"policies":{"BlockAboutConfig":true,"_kintrinsic":{"managed":true},"WebsiteFilter":{"Block":["<all_urls>"]}}}"#,
            // Pre-marker releases: the static hardening block alone.
            r#"{"policies":{"BlockAboutConfig":true,"DisablePrivateBrowsing":true,
                "DisableDeveloperTools":true,"DisableSafeMode":true,"DisableTelemetry":true,
                "DisableFirefoxStudies":true,"DisableEncryptedClientHello":true,
                "DNSOverHTTPS":{"Enabled":false,"Locked":true}}}"#,
        ] {
            let (dir, paths) = fixture();
            std::fs::write(&paths.policies, body).unwrap();
            std::fs::write(&paths.marker, "1\n").unwrap();
            let out = retract::run(&paths, &|_| {});
            assert_eq!(out.removed, vec![paths.policies.clone()]);
            assert!(!paths.policies.exists());
            assert!(!paths.marker.exists(), "marker goes with the policy");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_administrator_replacement_is_kept() {
        let (dir, paths) = fixture();
        let theirs = r#"{"policies":{"DisableAppUpdate":true}}"#;
        std::fs::write(&paths.policies, theirs).unwrap();
        std::fs::write(&paths.dns_plan, "{\"unrelated\":1}").unwrap();
        let out = retract::run(&paths, &|_| {});
        assert!(out.removed.is_empty());
        assert_eq!(out.left_alone.len(), 2);
        assert_eq!(std::fs::read_to_string(&paths.policies).unwrap(), theirs);
        assert!(paths.dns_plan.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_our_half_goes_when_the_other_is_foreign() {
        let (dir, paths) = fixture();
        std::fs::write(&paths.policies, r#"{"policies":{"DisableAppUpdate":true}}"#).unwrap();
        std::fs::write(
            &paths.dns_plan,
            r#"{"mode":"locked","_kintrinsic":{"managed":true}}"#,
        )
        .unwrap();
        let out = retract::run(&paths, &|_| {});
        assert_eq!(out.removed, vec![paths.dns_plan.clone()]);
        assert!(paths.policies.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_there_is_a_clean_no_op() {
        let (dir, paths) = fixture();
        let out = retract::run(&paths, &|_| {});
        assert_eq!(out, retract::Outcome::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}

//! While a ward is locked, nothing of theirs may run outside their frozen
//! slice. The freeze covers `user.slice/user-<uid>.slice`, but a job the ward
//! scheduled with cron or `at` runs as the ward in `system.slice`, where it is
//! never frozen and can close or out-grab the lock. Every locked tick, and
//! before the lock is spawned, such processes are killed.
//!
//! Spared, always: anything carrying uid 0 in any of its uids, a uid that is
//! not a lockable ward, and processes the warden itself started (its own
//! cgroup, or descended from it: the lock's "Ask for more time" runs as the
//! ward). A process whose uids or cgroup cannot be read is left alone.

use crate::proc_facts::{self, ProcFacts};
use std::path::Path;

/// Who the warden is, for telling its own children apart.
#[derive(Debug, Clone)]
pub struct Warden {
    pub pid: u32,
    /// The warden's own cgroup; only root can place a process in it.
    pub cgroup: Option<String>,
}

impl Warden {
    /// This process, read from the real `/proc`.
    pub fn current() -> Self {
        let pid = std::process::id();
        let cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|c| proc_facts::parse_cgroup(&c));
        Warden { pid, cgroup }
    }
}

/// Whether `f` is a process of the locked ward `ward` running outside their
/// slice that the warden did not start. `from_warden` is whether its ancestry
/// reaches the warden. Pure.
pub fn is_escapee(f: &ProcFacts, ward: u32, warden: &Warden, from_warden: bool) -> bool {
    if ward == 0 || f.uids.contains(&0) || !f.uids.contains(&ward) {
        return false;
    }
    if f.pid == warden.pid || from_warden {
        return false;
    }
    let Some(cg) = f.cgroup.as_deref() else {
        return false;
    };
    // The warden's own cgroup is root-only to join, and a service cgroup is
    // never the root `/`; refuse that degenerate case rather than spare all.
    if let Some(own) = warden.cgroup.as_deref().filter(|c| *c != "/") {
        if proc_facts::cgroup_within(cg, own) {
            return false;
        }
    }
    !proc_facts::cgroup_within(cg, &proc_facts::ward_slice_cgroup(ward))
}

/// One kill: `(ward uid, process name, pid)`.
pub type Killed = (u32, String, u32);

/// Scan `root` for escapees of each uid in `locked` (already filtered to
/// lockable wards by the caller; uid 0 is refused here too) and pass each to
/// `kill`, which re-checks and signals. Returns what was killed.
pub fn sweep(
    root: &Path,
    locked: &[u32],
    warden: &Warden,
    mut kill: impl FnMut(&ProcFacts) -> bool,
) -> Vec<Killed> {
    let wards: Vec<u32> = locked.iter().copied().filter(|u| *u != 0).collect();
    let mut out = Vec::new();
    if wards.is_empty() {
        return out;
    }
    for pid in proc_facts::list_pids(root) {
        let Some(f) = proc_facts::read_facts(root, pid) else {
            continue;
        };
        let Some(ward) = wards.iter().copied().find(|w| f.uids.contains(w)) else {
            continue;
        };
        // Cheap test first; the ancestry walk only for a candidate.
        if !is_escapee(&f, ward, warden, false) {
            continue;
        }
        if proc_facts::descends_from(root, pid, warden.pid) {
            continue;
        }
        if kill(&f) {
            out.push((ward, f.name.clone(), pid));
        }
    }
    out
}

/// Remembers which `(uid, name)` pairs have been logged, so a cron job that
/// respawns every minute writes one journal line, not one per kill.
#[derive(Default)]
pub struct LogOnce {
    seen: std::collections::HashSet<(u32, String)>,
}

impl LogOnce {
    /// Whether this pair is new (and so worth a line). Bounded, so a ward
    /// cannot grow the set without limit by inventing names.
    pub fn first(&mut self, uid: u32, name: &str) -> bool {
        if self.seen.len() >= 512 {
            return false;
        }
        self.seen.insert((uid, name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_facts::fake::FakeProc;

    const WARD: u32 = 1001;
    const OTHER: u32 = 1002;

    fn warden() -> Warden {
        Warden {
            pid: 10,
            cgroup: Some("/system.slice/charterd.service".into()),
        }
    }

    fn tree() -> FakeProc {
        let p = FakeProc::new("escape");
        p.add(1, 0, 0, "/init.scope", "systemd");
        p.add(10, 1, 0, "/system.slice/charterd.service", "charterd");
        // The lock (root) and the ask it runs as the ward.
        p.add(11, 10, 0, "/system.slice/charterd.service", "charter-lock");
        p.add(12, 11, WARD, "/system.slice/charterd.service", "charter");
        // The ward's own session, frozen with the slice.
        p.add(
            20,
            1,
            WARD,
            "/user.slice/user-1001.slice/session-2.scope",
            "cinnamon",
        );
        // The escape: a cron job and its child.
        p.add(30, 1, 0, "/system.slice/cron.service", "cron");
        p.add(31, 30, WARD, "/system.slice/cron.service", "sh");
        p.add(32, 31, WARD, "/system.slice/cron.service", "xkill");
        // Another child's cron job (not locked).
        p.add(40, 30, OTHER, "/system.slice/cron.service", "sh");
        // A setuid-root program the ward started from cron.
        p.add_uids(50, 31, [WARD, 0, 0], "/system.slice/cron.service", "sudo");
        p
    }

    #[test]
    fn only_the_locked_wards_processes_outside_their_slice_are_killed() {
        let p = tree();
        let mut asked = Vec::new();
        let killed = sweep(p.root(), &[WARD], &warden(), |f| {
            asked.push(f.pid);
            true
        });
        let mut pids: Vec<u32> = killed.iter().map(|k| k.2).collect();
        pids.sort();
        assert_eq!(pids, vec![31, 32]);
        assert_eq!(asked.len(), 2);
        assert!(killed.iter().all(|k| k.0 == WARD));
    }

    #[test]
    fn nothing_is_killed_for_root_or_with_no_locked_ward() {
        let p = tree();
        assert!(sweep(p.root(), &[], &warden(), |_| true).is_empty());
        assert!(sweep(p.root(), &[0], &warden(), |_| true).is_empty());
    }

    #[test]
    fn a_saved_uid_alone_is_enough() {
        let p = FakeProc::new("saved");
        p.add_uids(60, 1, [2000, 2000, WARD], "/system.slice/x.service", "x");
        let killed = sweep(p.root(), &[WARD], &warden(), |_| true);
        assert_eq!(killed.len(), 1);
    }

    #[test]
    fn a_failed_kill_is_not_reported() {
        let p = tree();
        assert!(sweep(p.root(), &[WARD], &warden(), |_| false).is_empty());
    }

    #[test]
    fn the_warden_s_children_are_spared_even_if_reparented() {
        let w = warden();
        let f = ProcFacts {
            pid: 70,
            uids: [WARD; 3],
            ppid: 1,
            start_time: 1,
            cgroup: Some("/system.slice/charterd.service".into()),
            name: "pactl".into(),
        };
        assert!(!is_escapee(&f, WARD, &w, false));
        // An unreadable cgroup is left alone.
        let unknown = ProcFacts { cgroup: None, ..f };
        assert!(!is_escapee(&unknown, WARD, &w, false));
    }

    #[test]
    fn a_root_warden_cgroup_spares_nothing_by_accident() {
        let w = Warden {
            pid: 10,
            cgroup: Some("/".into()),
        };
        let f = ProcFacts {
            pid: 70,
            uids: [WARD; 3],
            ppid: 1,
            start_time: 1,
            cgroup: Some("/system.slice/cron.service".into()),
            name: "sh".into(),
        };
        assert!(is_escapee(&f, WARD, &w, false));
        assert!(!is_escapee(&f, WARD, &w, true));
    }

    #[test]
    fn a_name_is_logged_once() {
        let mut l = LogOnce::default();
        assert!(l.first(WARD, "sh"));
        assert!(!l.first(WARD, "sh"));
        assert!(l.first(OTHER, "sh"));
    }
}

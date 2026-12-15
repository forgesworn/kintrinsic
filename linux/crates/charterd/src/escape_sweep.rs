//! While a ward is locked, nothing of theirs may run outside their frozen
//! slice. The freeze covers `user.slice/user-<uid>.slice`, but a job the ward
//! scheduled with cron or `at` runs as the ward in `system.slice`, where it is
//! never frozen and can close or out-grab the lock. Every locked tick, and
//! before the lock is spawned, such processes are killed, in passes repeated
//! until two in a row find nothing (bounded in count and time). A pass that
//! finds a process but is too late to kill it counts as finding one; a zombie,
//! or a process already killed this tick and not yet gone, does not. Each
//! pass reads the newest pids first, so a job that forks and exits does not
//! outrun the listing.
//!
//! Residual: a fork chain faster than the bound survives that tick and is
//! taken up on the next; the journal says when the bound was reached. The
//! source is closed by `cron.deny` and `at.deny` naming the wards (packaging).
//!
//! Only what the ward started is killed, judged by the audit login uid, which
//! `pam_loginuid` sets for cron and `at` jobs and an unprivileged process
//! cannot change: a login uid equal to the ward's is theirs; an unset or
//! unreadable one counts only inside the cron or `at` service's cgroup; any
//! other login uid (a guardian's `sudo -u`, a service with `User=` the ward,
//! a container whose uid happens to match) is spared.
//!
//! Spared, always: anything carrying uid 0 in any of its uids, a uid that is
//! not a lockable ward, anything in another user's slice or in a session
//! scope, and processes the warden itself started (its own cgroup, or
//! descended from it: the lock's "Ask for more time" runs as the ward). A
//! process whose uids or cgroup cannot be read is left alone.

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
    if proc_facts::cgroup_within(cg, &proc_facts::ward_slice_cgroup(ward)) {
        return false;
    }
    // Another user's slice, or anyone's login session, is never ours to touch.
    if proc_facts::cgroup_within(cg, "/user.slice")
        || cg
            .split('/')
            .any(|c| c.starts_with("session-") && c.ends_with(".scope"))
    {
        return false;
    }
    match f.loginuid {
        Some(l) => l == ward,
        None => in_job_scheduler(cg),
    }
}

/// The cron and `at` services, whose jobs run outside the ward's slice.
const JOB_SCHEDULERS: &[&str] = &[
    "/system.slice/cron.service",
    "/system.slice/crond.service",
    "/system.slice/cronie.service",
    "/system.slice/atd.service",
];

fn in_job_scheduler(cg: &str) -> bool {
    JOB_SCHEDULERS
        .iter()
        .any(|s| proc_facts::cgroup_within(cg, s))
}

/// One kill: `(ward uid, process name, pid)`.
pub type Killed = (u32, String, u32);

/// Scan `root` for escapees of each uid in `locked` (already filtered to
/// lockable wards by the caller; uid 0 is refused here too) and pass each to
/// `kill`, which re-checks and signals. Newest pids first: a process that
/// forks and exits is read as soon as it is listed. Returns every escapee
/// found, with whether it was killed (it may have gone first). A zombie, or
/// a `(pid, start time)` in `killed` (killed earlier this tick, still
/// dying), is not found again; each new kill is added to `killed`.
pub fn sweep(
    root: &Path,
    locked: &[u32],
    warden: &Warden,
    killed: &mut std::collections::HashSet<(u32, u64)>,
    mut kill: impl FnMut(&ProcFacts) -> bool,
) -> Vec<(Killed, bool)> {
    let wards: Vec<u32> = locked.iter().copied().filter(|u| *u != 0).collect();
    let mut out = Vec::new();
    if wards.is_empty() {
        return out;
    }
    let mut pids = proc_facts::list_pids(root);
    pids.sort_unstable_by(|a, b| b.cmp(a));
    for pid in pids {
        let Some(f) = proc_facts::read_facts(root, pid) else {
            continue;
        };
        let Some(ward) = wards.iter().copied().find(|w| f.uids.contains(w)) else {
            continue;
        };
        if killed.contains(&(pid, f.start_time)) || proc_facts::is_zombie(root, pid) {
            continue;
        }
        // Cheap test first; the ancestry walk only for a candidate.
        if !is_escapee(&f, ward, warden, false) {
            continue;
        }
        if proc_facts::descends_from(root, pid, warden.pid) {
            continue;
        }
        let done = kill(&f);
        if done {
            killed.insert((pid, f.start_time));
        }
        out.push(((ward, f.name.clone(), pid), done));
    }
    out
}

/// The most passes, and the longest time, one tick's sweep may take.
pub const MAX_PASSES: usize = 16;
pub const PASS_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Passes in a row that must find nothing before the sweep is over: one can
/// miss a process that was replaced between the listing and the read.
const QUIET_PASSES: usize = 2;

/// [`sweep`] repeated until [`QUIET_PASSES`] in a row find nothing, at most
/// `max_passes` times and while `budget` lasts. Returns everything killed, and whether the bound
/// stopped it with escapees still being found.
pub fn sweep_until_quiet(
    root: &Path,
    locked: &[u32],
    warden: &Warden,
    max_passes: usize,
    budget: std::time::Duration,
    mut kill: impl FnMut(&ProcFacts) -> bool,
) -> (Vec<Killed>, bool) {
    let start = std::time::Instant::now();
    let mut all = Vec::new();
    let mut quiet = 0;
    let mut killed = std::collections::HashSet::new();
    for _ in 0..max_passes {
        let found = sweep(root, locked, warden, &mut killed, &mut kill);
        quiet = if found.is_empty() { quiet + 1 } else { 0 };
        all.extend(
            found
                .into_iter()
                .filter(|(_, killed)| *killed)
                .map(|(k, _)| k),
        );
        if quiet >= QUIET_PASSES || start.elapsed() >= budget {
            break;
        }
    }
    (all, quiet == 0)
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
        let killed = sweep(p.root(), &[WARD], &warden(), &mut Default::default(), |f| {
            asked.push(f.pid);
            true
        });
        let mut pids: Vec<u32> = killed.iter().map(|(k, _)| k.2).collect();
        pids.sort();
        assert_eq!(pids, vec![31, 32]);
        assert_eq!(asked.len(), 2);
        assert!(killed.iter().all(|(k, done)| k.0 == WARD && *done));
    }

    #[test]
    fn nothing_is_killed_for_root_or_with_no_locked_ward() {
        let p = tree();
        assert!(sweep(p.root(), &[], &warden(), &mut Default::default(), |_| true).is_empty());
        assert!(sweep(p.root(), &[0], &warden(), &mut Default::default(), |_| true).is_empty());
    }

    #[test]
    fn a_saved_uid_alone_is_enough() {
        let p = FakeProc::new("saved");
        p.add_uids(60, 1, [2000, 2000, WARD], "/system.slice/cron.service", "x");
        p.set_loginuid(60, Some(WARD));
        let killed = sweep(
            p.root(),
            &[WARD],
            &warden(),
            &mut Default::default(),
            |_| true,
        );
        assert_eq!(killed.len(), 1);
    }

    #[test]
    fn only_what_the_ward_started_is_killed() {
        let p = FakeProc::new("loginuid");
        // A guardian's `sudo -u ward rsync`, from their own session and from
        // a system unit: the guardian's login uid.
        p.add(
            61,
            1,
            WARD,
            "/user.slice/user-1000.slice/session-3.scope",
            "rsync",
        );
        p.set_loginuid(61, Some(1000));
        p.add(62, 1, WARD, "/system.slice/backup.service", "rsync");
        p.set_loginuid(62, Some(1000));
        // A service with User=ward, and a container process whose uid
        // matches: no login uid, and not a job scheduler.
        p.add(63, 1, WARD, "/system.slice/sync.service", "sync");
        p.set_loginuid(63, None);
        p.add(64, 1, WARD, "/machine.slice/libpod-ab.scope", "nginx");
        p.set_loginuid(64, None);
        // Even with the ward's login uid, another user's slice or a session
        // scope elsewhere is spared.
        p.add(65, 1, WARD, "/user.slice/user-1000.slice/app.slice/x", "x");
        p.set_loginuid(65, Some(WARD));
        p.add(66, 1, WARD, "/system.slice/session-9.scope", "x");
        p.set_loginuid(66, Some(WARD));
        // The ward's cron job without pam_loginuid, and their `at` job.
        p.add(67, 1, WARD, "/system.slice/cron.service", "sh");
        p.set_loginuid(67, None);
        p.add(68, 1, WARD, "/system.slice/atd.service", "sh");
        p.set_loginuid(68, None);
        // The ward's login uid in some other system cgroup.
        p.add(69, 1, WARD, "/system.slice/x.service", "x");
        let mut pids: Vec<u32> = sweep(
            p.root(),
            &[WARD],
            &warden(),
            &mut Default::default(),
            |_| true,
        )
        .iter()
        .map(|(k, _)| k.2)
        .collect();
        pids.sort();
        assert_eq!(pids, vec![67, 68, 69]);
    }

    #[test]
    fn a_failed_kill_is_not_reported() {
        let p = tree();
        let (killed, bounded) =
            sweep_until_quiet(p.root(), &[WARD], &warden(), 3, PASS_BUDGET, |_| false);
        assert!(killed.is_empty());
        assert!(bounded, "what could not be killed is still there");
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
            loginuid: Some(WARD),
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
            loginuid: Some(WARD),
        };
        assert!(is_escapee(&f, WARD, &w, false));
        assert!(!is_escapee(&f, WARD, &w, true));
    }

    /// A job that forks a child and exits as it is killed: each pass finds
    /// the next generation, until one finds nothing.
    #[test]
    fn passes_repeat_until_a_fork_chain_is_gone_within_a_bound() {
        fn spawn(p: &FakeProc, pid: u32) {
            p.add(pid, 1, WARD, "/system.slice/cron.service", "sh");
        }
        fn chain(p: &FakeProc, last: u32) -> impl FnMut(&ProcFacts) -> bool + '_ {
            move |f: &ProcFacts| {
                std::fs::remove_dir_all(p.root().join(f.pid.to_string())).unwrap();
                if f.pid < last {
                    spawn(p, f.pid + 1);
                }
                true
            }
        }
        let p = FakeProc::new("forks");
        let w = warden();
        spawn(&p, 100);
        let (killed, bounded) =
            sweep_until_quiet(p.root(), &[WARD], &w, 16, PASS_BUDGET, chain(&p, 105));
        assert_eq!(killed.len(), 6);
        assert!(!bounded);
        // A chain longer than the bound is reported as such.
        spawn(&p, 200);
        let (killed, bounded) =
            sweep_until_quiet(p.root(), &[WARD], &w, 4, PASS_BUDGET, chain(&p, 299));
        assert_eq!(killed.len(), 4);
        assert!(bounded);
    }

    /// The same chain when every kill comes too late: the process has already
    /// been replaced. The sweep keeps going, and says it was outrun.
    #[test]
    fn a_process_gone_before_its_kill_still_counts_as_found() {
        let p = FakeProc::new("outrun");
        let replace = |last: u32| {
            let p = &p;
            move |f: &ProcFacts| {
                std::fs::remove_dir_all(p.root().join(f.pid.to_string())).unwrap();
                if f.pid < last {
                    p.add(f.pid + 1, 1, WARD, "/system.slice/cron.service", "sh");
                }
                false
            }
        };
        let run = |max, last| {
            sweep_until_quiet(
                p.root(),
                &[WARD],
                &warden(),
                max,
                PASS_BUDGET,
                replace(last),
            )
        };
        p.add(100, 1, WARD, "/system.slice/cron.service", "sh");
        assert_eq!(run(4, 199), (vec![], true));
        // Four generations on, it is still there to be found, then it ends.
        assert!(p.root().join("104").exists());
        assert_eq!(run(16, 106), (vec![], false));
        assert!(!p.root().join("106").exists());
    }

    #[test]
    fn a_zombie_is_not_found() {
        let p = FakeProc::new("zombie");
        p.add(100, 1, WARD, "/system.slice/cron.service", "sh");
        p.set_state(100, 'Z');
        assert!(sweep(
            p.root(),
            &[WARD],
            &warden(),
            &mut Default::default(),
            |_| true
        )
        .is_empty());
        let (killed, bounded) =
            sweep_until_quiet(p.root(), &[WARD], &warden(), 16, PASS_BUDGET, |_| true);
        assert!(killed.is_empty() && !bounded);
    }

    /// A killed process is still listed until the kernel has torn it down:
    /// that is not a new find, so the sweep still ends.
    #[test]
    fn a_process_killed_this_tick_and_still_listed_does_not_keep_the_sweep_going() {
        let p = FakeProc::new("dying");
        p.add(100, 1, WARD, "/system.slice/cron.service", "sh");
        let mut asked = 0;
        let (killed, bounded) =
            sweep_until_quiet(p.root(), &[WARD], &warden(), 16, PASS_BUDGET, |_| {
                asked += 1;
                true
            });
        assert_eq!((killed.len(), asked, bounded), (1, 1, false));
        // The same pid with a later start time is a new process.
        let stat = p.root().join("100").join("stat");
        let line = std::fs::read_to_string(&stat).unwrap();
        std::fs::write(&stat, line.replace(" 1100\n", " 2100\n")).unwrap();
        let mut seen = std::collections::HashSet::from([(100, 1100)]);
        let found = sweep(p.root(), &[WARD], &warden(), &mut seen, |_| true);
        assert_eq!(found.len(), 1);
        assert!(seen.contains(&(100, 2100)));
    }

    #[test]
    fn the_newest_process_is_read_first() {
        let p = FakeProc::new("newest");
        for pid in [9, 100, 31] {
            p.add(pid, 1, WARD, "/system.slice/cron.service", "sh");
        }
        let found = sweep(
            p.root(),
            &[WARD],
            &warden(),
            &mut Default::default(),
            |_| true,
        );
        let pids: Vec<u32> = found.iter().map(|(k, _)| k.2).collect();
        assert_eq!(pids, vec![100, 31, 9]);
    }

    #[test]
    fn a_name_is_logged_once() {
        let mut l = LogOnce::default();
        assert!(l.first(WARD, "sh"));
        assert!(!l.first(WARD, "sh"));
        assert!(l.first(OTHER, "sh"));
    }
}

//! A small, root-relative reader of the `/proc` facts the warden acts on
//! (uids, parent, start time, cgroup), plus a kill that goes through a pidfd
//! and re-checks the process first. Every reader takes the proc root as a
//! path, so the decisions built on it are tested against a fake tree.

use std::path::Path;

/// What the warden knows about one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcFacts {
    pub pid: u32,
    /// Real, effective and saved uid, from the `Uid:` line of `status`.
    pub uids: [u32; 3],
    pub ppid: u32,
    /// Field 22 of `stat`, in clock ticks since boot: with the pid, the
    /// process's identity (a reused pid has a later start time).
    pub start_time: u64,
    /// The unified (v2) cgroup path, else the systemd (v1) one.
    pub cgroup: Option<String>,
    /// `Name:` from `status` (the kernel's comm, at most 15 bytes).
    pub name: String,
    /// The audit login uid (`loginuid`): who logged in to start the session
    /// this process descends from. Set by `pam_loginuid` (login, cron, atd)
    /// and fixed for an unprivileged process. `None` when unset, missing or
    /// unreadable.
    pub loginuid: Option<u32>,
}

/// Every numeric entry under `root`.
pub fn list_pids(root: &Path) -> Vec<u32> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok()))
        .collect()
}

/// Read one process's facts; `None` if it has gone or anything is unreadable.
pub fn read_facts(root: &Path, pid: u32) -> Option<ProcFacts> {
    let dir = root.join(pid.to_string());
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let (ppid, start_time) = parse_stat(&stat)?;
    let cgroup = std::fs::read_to_string(dir.join("cgroup"))
        .ok()
        .and_then(|c| parse_cgroup(&c));
    Some(ProcFacts {
        pid,
        uids: parse_uids(&status)?,
        ppid,
        start_time,
        cgroup,
        name: status_field(&status, "Name:")
            .unwrap_or_default()
            .to_string(),
        loginuid: std::fs::read_to_string(dir.join("loginuid"))
            .ok()
            .and_then(|l| parse_loginuid(&l)),
    })
}

/// A `loginuid` file's uid; the kernel's "unset" value (`(uid_t)-1`) is
/// `None`, as is anything unparsable.
pub fn parse_loginuid(doc: &str) -> Option<u32> {
    doc.trim().parse::<u32>().ok().filter(|u| *u != u32::MAX)
}

/// The thread group (process) a pid belongs to: itself for a process, its
/// leader for a thread id. `None` if it has gone or is unreadable.
pub fn thread_group(root: &Path, pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(root.join(pid.to_string()).join("status")).ok()?;
    status_field(&status, "Tgid:")?.parse().ok()
}

fn status_field<'a>(status: &'a str, key: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(str::trim)
}

/// Real, effective and saved uid from a `status` document.
pub fn parse_uids(status: &str) -> Option<[u32; 3]> {
    let mut it = status_field(status, "Uid:")?
        .split_whitespace()
        .map(|f| f.parse::<u32>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

/// `(ppid, start_time)` from a `stat` line, parsed after the LAST `)`: the
/// comm field can hold spaces and brackets of the process's choosing.
pub fn parse_stat(stat: &str) -> Option<(u32, u64)> {
    let after = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    // `after` starts at field 3 (state), so field N is index N - 3.
    let ppid = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((ppid, start))
}

/// The state letter (field 3) of a `stat` line.
pub fn parse_state(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

/// Whether `pid` under `root` is a zombie: it has exited and only waits to
/// be reaped, so there is nothing left to kill.
pub fn is_zombie(root: &Path, pid: u32) -> bool {
    std::fs::read_to_string(root.join(pid.to_string()).join("stat"))
        .ok()
        .and_then(|s| parse_state(&s))
        == Some('Z')
}

/// The cgroup path from a `cgroup` document: the unified `0::` line, else the
/// `name=systemd` line of a v1 hierarchy.
pub fn parse_cgroup(doc: &str) -> Option<String> {
    let mut v1 = None;
    for line in doc.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(ctrl), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if id == "0" && ctrl.is_empty() {
            return Some(path.to_string());
        }
        if ctrl == "name=systemd" {
            v1 = Some(path.to_string());
        }
    }
    v1
}

/// Whether `cgroup` is `base` itself or inside it (a path-component prefix,
/// so `user-1001.slice` never matches `user-10010.slice`).
pub fn cgroup_within(cgroup: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    cgroup == base
        || cgroup
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The cgroup path of a ward's whole user slice, as `/proc/<pid>/cgroup`
/// renders it.
pub fn ward_slice_cgroup(uid: u32) -> String {
    format!("/user.slice/user-{uid}.slice")
}

/// Whether `pid` has `ancestor` among its parents (bounded, cycle-safe).
pub fn descends_from(root: &Path, pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        if cur == ancestor {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        let Some((ppid, _)) = std::fs::read_to_string(root.join(cur.to_string()).join("stat"))
            .ok()
            .and_then(|s| parse_stat(&s))
        else {
            return false;
        };
        if ppid == cur {
            return false;
        }
        cur = ppid;
    }
    false
}

/// Send `signal` through a pidfd, once `still_same` confirms (after the pidfd
/// is open, so the pid cannot be reused in between) that it is still the
/// process that was judged. `false` when it had gone, changed, or the kernel
/// refused.
pub fn pidfd_signal(pid: u32, signal: i32, still_same: impl FnOnce() -> bool) -> bool {
    // SAFETY: plain syscalls on integers; the fd is closed below.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return false;
    }
    let fd = fd as libc::c_int;
    let sent = still_same()
        && unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } == 0;
    unsafe {
        libc::close(fd);
    }
    sent
}

/// SIGKILL `facts.pid` under `root` (normally `/proc`) if it still has the
/// same start time, uids, login uid and cgroup it was judged on.
pub fn kill_if_unchanged(root: &Path, facts: &ProcFacts) -> bool {
    pidfd_signal(facts.pid, libc::SIGKILL, || {
        read_facts(root, facts.pid).is_some_and(|now| unchanged(facts, &now))
    })
}

/// Whether `now` is still the process judged as `then`, in every fact a
/// kill decision rests on.
pub fn unchanged(then: &ProcFacts, now: &ProcFacts) -> bool {
    now.start_time == then.start_time
        && now.uids == then.uids
        && now.loginuid == then.loginuid
        && now.cgroup == then.cgroup
}

#[cfg(test)]
pub(crate) mod fake {
    //! A fake `/proc` tree for tests.
    use std::path::{Path, PathBuf};

    pub struct FakeProc {
        pub dir: PathBuf,
    }

    impl FakeProc {
        pub fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "charterd-fakeproc-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            FakeProc { dir }
        }

        pub fn root(&self) -> &Path {
            &self.dir
        }

        /// Add a process with every uid set to `uid`.
        pub fn add(&self, pid: u32, ppid: u32, uid: u32, cgroup: &str, name: &str) {
            self.add_uids(pid, ppid, [uid, uid, uid], cgroup, name);
        }

        pub fn add_uids(&self, pid: u32, ppid: u32, uids: [u32; 3], cgroup: &str, name: &str) {
            let d = self.dir.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("status"),
                format!(
                    "Name:\t{name}\nTgid:\t{pid}\nPPid:\t{ppid}\nUid:\t{}\t{}\t{}\t{}\n",
                    uids[0], uids[1], uids[2], uids[0]
                ),
            )
            .unwrap();
            // Fields 3..=22: state, ppid, then 17 fillers, then start time.
            let fillers = vec!["0"; 17].join(" ");
            std::fs::write(
                d.join("stat"),
                format!("{pid} ({name}) S {ppid} {fillers} {}\n", 1000 + pid),
            )
            .unwrap();
            std::fs::write(d.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
            // A session's processes carry the uid that logged in.
            self.set_loginuid(pid, Some(uids[0]));
        }

        /// Add thread `tid` of process `leader` (which must exist): its own
        /// entry, as `/proc/<tid>` reads, with the leader's ids.
        pub fn add_thread(&self, tid: u32, leader: u32) {
            let from = self.dir.join(leader.to_string());
            let to = self.dir.join(tid.to_string());
            std::fs::create_dir_all(&to).unwrap();
            for f in ["stat", "cgroup", "loginuid"] {
                let _ = std::fs::copy(from.join(f), to.join(f));
            }
            let status = std::fs::read_to_string(from.join("status")).unwrap();
            std::fs::write(to.join("status"), status).unwrap();
        }

        /// Set (`None`: unset, as the kernel writes it) a process's login uid.
        pub fn set_loginuid(&self, pid: u32, uid: Option<u32>) {
            let d = self.dir.join(pid.to_string());
            std::fs::write(d.join("loginuid"), uid.unwrap_or(u32::MAX).to_string()).unwrap();
        }

        /// Set a process's state letter (`Z`: a zombie).
        pub fn set_state(&self, pid: u32, state: char) {
            let f = self.dir.join(pid.to_string()).join("stat");
            let stat = std::fs::read_to_string(&f).unwrap();
            let at = stat.rfind(')').unwrap() + 2;
            let mut out = stat[..at].to_string();
            out.push(state);
            out.push_str(&stat[at + 1..]);
            std::fs::write(f, out).unwrap();
        }

        /// Move a process to another cgroup.
        pub fn set_cgroup(&self, pid: u32, cgroup: &str) {
            let d = self.dir.join(pid.to_string());
            std::fs::write(d.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
        }
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeProc;
    use super::*;

    #[test]
    fn stat_is_parsed_after_the_last_bracket() {
        let fillers = vec!["0"; 17].join(" ");
        let line = format!("42 (evil) 1 2 3) S 7 {fillers} 99887\n");
        assert_eq!(parse_stat(&line), Some((7, 99887)));
        assert_eq!(parse_state(&line), Some('S'));
    }

    #[test]
    fn uids_are_real_effective_saved() {
        let s = "Name:\tx\nUid:\t1001\t0\t1002\t0\n";
        assert_eq!(parse_uids(s), Some([1001, 0, 1002]));
        assert_eq!(parse_uids("Name:\tx\n"), None);
    }

    #[test]
    fn the_unified_cgroup_line_wins_over_v1() {
        let doc = "1:name=systemd:/system.slice/cron.service\n0::/user.slice/user-1001.slice/session-2.scope\n";
        assert_eq!(
            parse_cgroup(doc).as_deref(),
            Some("/user.slice/user-1001.slice/session-2.scope")
        );
        assert_eq!(
            parse_cgroup("1:name=systemd:/system.slice/cron.service\n").as_deref(),
            Some("/system.slice/cron.service")
        );
        assert_eq!(parse_cgroup("garbage"), None);
    }

    #[test]
    fn cgroup_containment_is_by_whole_components() {
        let slice = ward_slice_cgroup(1001);
        assert!(cgroup_within("/user.slice/user-1001.slice", &slice));
        assert!(cgroup_within(
            "/user.slice/user-1001.slice/session-2.scope",
            &slice
        ));
        assert!(!cgroup_within(
            "/user.slice/user-10010.slice/session-2.scope",
            &slice
        ));
        assert!(!cgroup_within("/system.slice/cron.service", &slice));
    }

    #[test]
    fn facts_and_ancestry_read_from_a_fake_tree() {
        let p = FakeProc::new("facts");
        p.add(10, 1, 0, "/system.slice/charterd.service", "charterd");
        p.add(20, 10, 1001, "/system.slice/charterd.service", "runuser");
        p.add(30, 1, 1001, "/system.slice/cron.service", "bash");
        let f = read_facts(p.root(), 20).unwrap();
        assert_eq!(f.uids, [1001; 3]);
        assert_eq!(f.ppid, 10);
        assert_eq!(f.start_time, 1020);
        assert_eq!(f.name, "runuser");
        assert_eq!(f.loginuid, Some(1001));
        p.set_loginuid(20, None);
        assert_eq!(read_facts(p.root(), 20).unwrap().loginuid, None);
        std::fs::remove_file(p.root().join("20/loginuid")).unwrap();
        assert_eq!(read_facts(p.root(), 20).unwrap().loginuid, None);
        assert!(descends_from(p.root(), 20, 10));
        assert!(!descends_from(p.root(), 30, 10));
        assert!(read_facts(p.root(), 99).is_none());
        let mut pids = list_pids(p.root());
        pids.sort();
        assert_eq!(pids, vec![10, 20, 30]);
    }

    #[test]
    fn a_changed_login_uid_or_cgroup_is_a_different_judgement() {
        let p = FakeProc::new("unchanged");
        p.add(30, 1, 1001, "/system.slice/cron.service", "sh");
        let then = read_facts(p.root(), 30).unwrap();
        assert!(unchanged(&then, &read_facts(p.root(), 30).unwrap()));
        p.set_loginuid(30, Some(1000));
        assert!(!unchanged(&then, &read_facts(p.root(), 30).unwrap()));
        p.set_loginuid(30, Some(1001));
        p.set_cgroup(30, "/user.slice/user-1000.slice/session-3.scope");
        assert!(!unchanged(&then, &read_facts(p.root(), 30).unwrap()));
    }

    #[test]
    fn an_unset_login_uid_reads_as_none() {
        assert_eq!(parse_loginuid("4294967295"), None);
        assert_eq!(parse_loginuid("1001\n"), Some(1001));
        assert_eq!(parse_loginuid("x"), None);
    }

    #[test]
    fn a_pidfd_kill_reaches_only_the_process_still_judged() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let real = Path::new("/proc");
        let mut facts = read_facts(real, pid).unwrap();
        // A changed start time is a different process: nothing is sent.
        facts.start_time += 1;
        assert!(!kill_if_unchanged(real, &facts));
        assert!(child.try_wait().unwrap().is_none());
        facts.start_time -= 1;
        assert!(kill_if_unchanged(real, &facts));
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
}

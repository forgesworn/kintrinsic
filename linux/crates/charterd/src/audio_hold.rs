//! Silence a ward's sound before their slice is frozen. The sound server
//! (PipeWire or PulseAudio) runs inside the slice, so a card that was playing
//! when the freeze landed keeps looping its last buffer until the thaw.
//!
//! On the unlocked -> locked edge, before the freeze, the ward's sinks are
//! suspended with `pactl` run as the ward (privileges dropped in the child
//! itself, so it stays in a process group that is killed whole on timeout: a
//! sound server the ward controls must never hold up the freeze). Every locked tick
//! after, a playback stream still RUNNING whose owner is the ward's frozen,
//! root-installed sound server is killed (systemd restarts it after the thaw);
//! any other owner is only logged. After a thaw the sinks are resumed. The
//! ALSA mixer is never touched: a mute can be saved at shutdown and leave the
//! machine silent. No `pactl` or no session is a quiet no-op.

use crate::proc_facts::{self, ProcFacts};
use std::path::Path;
use std::time::{Duration, Instant};

/// The whole suspend step, listing included, must finish inside this.
pub const SUSPEND_BUDGET: Duration = Duration::from_millis(1500);

const PACTL: &str = "/usr/bin/pactl";

/// The root-installed sound servers whose frozen instance may be killed.
const SOUND_SERVERS: &[&str] = &["/usr/bin/pipewire", "/usr/bin/pulseaudio"];

/// One command: absolute program, arguments, the whole environment, and the
/// `(uid, gid)` to drop to before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub drop_to: Option<(u32, u32)>,
}

/// Runs one command to completion by `deadline`; `Some(stdout)` on success.
pub trait Runner {
    fn run(&self, cmd: &Invocation, deadline: Instant) -> Option<String>;
}

/// What to do for one ward this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioStep {
    Suspend,
    Resume,
    Nothing,
}

/// Per-ward lock state as last seen, for spotting the edges.
#[derive(Default)]
pub struct AudioEdges {
    last: std::collections::BTreeMap<u32, bool>,
}

impl AudioEdges {
    /// Record `locked` for `uid` and say what the change calls for. A ward
    /// not seen since the daemon started is treated as an edge both ways:
    /// a lock suspends (the startup thaw may have let sound play), and an
    /// unlock resumes (a crash may have left the sinks suspended).
    pub fn observe(&mut self, uid: u32, locked: bool) -> AudioStep {
        match (self.last.insert(uid, locked), locked) {
            (None | Some(false), true) => AudioStep::Suspend,
            (None | Some(true), false) => AudioStep::Resume,
            _ => AudioStep::Nothing,
        }
    }

    /// After a thaw outside the normal ticks (a recovery pause): every ward
    /// now counts as unlocked, so the next lock is an edge again. Returns the
    /// wards that were locked, whose sinks want resuming.
    pub fn thawed(&mut self) -> Vec<u32> {
        let was: Vec<u32> = self
            .last
            .iter()
            .filter(|(_, locked)| **locked)
            .map(|(uid, _)| *uid)
            .collect();
        for locked in self.last.values_mut() {
            *locked = false;
        }
        was
    }
}

/// The ward's pulse socket; without it there is no session to talk to, and
/// `pactl` is not run at all (so it can never autospawn a server).
pub fn pulse_socket(uid: u32) -> String {
    format!("/run/user/{uid}/pulse/native")
}

/// `pactl <args>` as the ward (`uid`, primary `gid`), with only the two
/// variables it needs and an absolute path.
pub fn pactl_invocation(uid: u32, gid: u32, args: &[&str]) -> Invocation {
    Invocation {
        program: PACTL.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: vec![
            ("XDG_RUNTIME_DIR".into(), format!("/run/user/{uid}")),
            ("PULSE_SERVER".into(), format!("unix:{}", pulse_socket(uid))),
        ],
        drop_to: Some((uid, gid)),
    }
}

/// A uid's primary gid, from a passwd document.
pub fn primary_gid(passwd: &str, uid: u32) -> Option<u32> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.get(2)?.parse::<u32>().ok()? == uid)
            .then(|| f.get(3)?.parse().ok())
            .flatten()
    })
}

/// Sink indices from `pactl list short sinks` (index, tab, name, ...).
pub fn parse_sink_indices(out: &str) -> Vec<u32> {
    out.lines()
        .filter_map(|l| l.split('\t').next()?.trim().parse().ok())
        .collect()
}

/// List the ward's sinks and set each suspended (`true`) or resumed, all by
/// `deadline`. Returns how many were set.
pub fn set_sinks_suspended(
    runner: &dyn Runner,
    uid: u32,
    gid: u32,
    suspended: bool,
    deadline: Instant,
) -> usize {
    let Some(list) = runner.run(
        &pactl_invocation(uid, gid, &["list", "short", "sinks"]),
        deadline,
    ) else {
        return 0;
    };
    let flag = if suspended { "1" } else { "0" };
    let mut done = 0;
    for idx in parse_sink_indices(&list) {
        if Instant::now() >= deadline {
            break;
        }
        let idx = idx.to_string();
        let cmd = pactl_invocation(uid, gid, &["suspend-sink", &idx, flag]);
        if runner.run(&cmd, deadline).is_some() {
            done += 1;
        }
    }
    done
}

/// Runs a command in its own process group, dropping to the ward in the child
/// itself (supplementary groups cleared, gid, uid, then no new privileges),
/// and SIGKILLs the whole group at the deadline, or once the command has
/// exited, before it is reaped (so the group id is still ours). Nothing it
/// started is left behind holding its output.
pub struct BoundedRunner;

impl Runner for BoundedRunner {
    fn run(&self, cmd: &Invocation, deadline: Instant) -> Option<String> {
        run_bounded(cmd, deadline)
    }
}

/// Between fork and exec: only async-signal-safe calls. As root, clear the
/// supplementary groups and set every gid and uid; otherwise the target must
/// already be us. Then no new privileges, and check the result.
fn drop_privileges(uid: u32, gid: u32) -> std::io::Result<()> {
    let fail = || Err(std::io::Error::last_os_error());
    // SAFETY: plain syscalls on integers, all async-signal-safe.
    unsafe {
        if libc::geteuid() == 0 {
            if libc::setgroups(0, std::ptr::null()) != 0 {
                return fail();
            }
            if libc::setresgid(gid, gid, gid) != 0 {
                return fail();
            }
            if libc::setresuid(uid, uid, uid) != 0 {
                return fail();
            }
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return fail();
        }
        if libc::getuid() != uid || libc::geteuid() != uid || libc::getegid() != gid {
            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
        }
    }
    Ok(())
}

/// Whether `pid` (our child) has exited, without reaping it.
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: a zeroed siginfo out-parameter for our own child.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        rc != 0 || info.si_pid() != 0
    }
}

/// See [`BoundedRunner`].
pub fn run_bounded(cmd: &Invocation, deadline: Instant) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    let mut c = Command::new(&cmd.program);
    c.args(&cmd.args)
        .env_clear()
        .envs(cmd.env.iter().map(|(k, v)| (k, v)))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some((uid, gid)) = cmd.drop_to {
        // SAFETY: the closure makes only async-signal-safe calls.
        unsafe {
            c.pre_exec(move || drop_privileges(uid, gid));
        }
    }
    let mut child = c.spawn().ok()?;
    let pid = child.id() as libc::pid_t;
    // Read on a side thread, so a full pipe can never stall the child.
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(64 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let in_time = loop {
        if exited_unreaped(pid) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Not reaped yet, so the group id cannot have been reused: anything the
    // command left running (holding the pipe open) goes with it.
    // SAFETY: signals our own child's process group.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let status = child.wait().ok()?;
    if !in_time || !status.success() {
        return None;
    }
    // The group is gone, so the pipe closes; still never wait past the
    // deadline.
    let wait = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(50));
    let out = rx.recv_timeout(wait).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// `(state, owner_pid)` from an ALSA substream `status` file; `None` when it
/// is closed or unreadable.
pub fn parse_pcm_status(doc: &str) -> Option<(String, Option<u32>)> {
    let mut state = None;
    let mut owner = None;
    for line in doc.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim() {
            "state" => state = Some(v.trim().to_string()),
            "owner_pid" => owner = v.trim().parse().ok(),
            _ => {}
        }
    }
    Some((state?, owner))
}

/// The owners of every RUNNING playback substream under `asound`
/// (`card*/pcm*p/sub*/status`).
pub fn running_playback_owners(asound: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    let dirs = |p: &Path, prefix: &str, suffix: &str| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
                    })
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    for card in dirs(asound, "card", "") {
        for pcm in dirs(&card, "pcm", "p") {
            for sub in dirs(&pcm, "sub", "") {
                let Ok(doc) = std::fs::read_to_string(sub.join("status")) else {
                    continue;
                };
                if let Some((state, Some(pid))) = parse_pcm_status(&doc) {
                    if state == "RUNNING" && !out.contains(&pid) {
                        out.push(pid);
                    }
                }
            }
        }
    }
    out
}

/// What to do about a running stream's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerVerdict {
    /// The ward's frozen, root-installed sound server: kill it.
    Kill,
    /// Something else of the ward's in their slice: log once.
    Report,
    /// Not this ward's, or not in their slice.
    Ignore,
}

/// Judge one owner. `exe` is its resolved executable and `exe_uid` the owner
/// of that file, read through the magic link. Pure.
pub fn judge_owner(
    f: &ProcFacts,
    ward: u32,
    exe: Option<&str>,
    exe_uid: Option<u32>,
) -> OwnerVerdict {
    let in_slice = f
        .cgroup
        .as_deref()
        .is_some_and(|c| proc_facts::cgroup_within(c, &proc_facts::ward_slice_cgroup(ward)));
    if ward == 0 || !in_slice || f.uids.contains(&0) || !f.uids.contains(&ward) {
        return OwnerVerdict::Ignore;
    }
    match (exe, exe_uid) {
        (Some(e), Some(0)) if SOUND_SERVERS.contains(&e) => OwnerVerdict::Kill,
        _ => OwnerVerdict::Report,
    }
}

/// One locked tick's check for `ward`: each running stream's owner is judged
/// and, if it is the frozen sound server, passed to `kill`. Returns the
/// `(verdict, facts)` of every owner that was not ignored.
pub fn locked_tick(
    asound: &Path,
    proc_root: &Path,
    ward: u32,
    exe_of: impl Fn(u32) -> (Option<String>, Option<u32>),
    mut kill: impl FnMut(&ProcFacts) -> bool,
) -> Vec<(OwnerVerdict, ProcFacts, bool)> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for owner in running_playback_owners(asound) {
        // ALSA records the thread that opened the stream, which may not be
        // the process: judge and kill its thread group (a pidfd refuses a
        // thread id).
        let Some(pid) = proc_facts::thread_group(proc_root, owner) else {
            continue;
        };
        if seen.contains(&pid) {
            continue;
        }
        seen.push(pid);
        let Some(f) = proc_facts::read_facts(proc_root, pid) else {
            continue;
        };
        let (exe, exe_uid) = exe_of(pid);
        match judge_owner(&f, ward, exe.as_deref(), exe_uid) {
            OwnerVerdict::Ignore => {}
            OwnerVerdict::Kill => {
                let killed = kill(&f);
                out.push((OwnerVerdict::Kill, f, killed));
            }
            OwnerVerdict::Report => out.push((OwnerVerdict::Report, f, false)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_facts::fake::FakeProc;
    use std::cell::RefCell;

    const WARD: u32 = 1001;
    const SLICE: &str =
        "/user.slice/user-1001.slice/user@1001.service/session.slice/pipewire.service";

    struct FakeRunner {
        calls: RefCell<Vec<Vec<String>>>,
        sinks: Option<&'static str>,
    }

    impl Runner for FakeRunner {
        fn run(&self, cmd: &Invocation, _deadline: Instant) -> Option<String> {
            let mut argv = vec![cmd.program.clone()];
            argv.extend(cmd.args.iter().cloned());
            self.calls.borrow_mut().push(argv.clone());
            if argv.iter().any(|a| a == "list") {
                self.sinks.map(str::to_string)
            } else {
                Some(String::new())
            }
        }
    }

    #[test]
    fn edges_suspend_on_lock_and_resume_on_unlock_or_first_sight() {
        let mut e = AudioEdges::default();
        assert_eq!(e.observe(WARD, false), AudioStep::Resume);
        assert_eq!(e.observe(WARD, false), AudioStep::Nothing);
        assert_eq!(e.observe(WARD, true), AudioStep::Suspend);
        assert_eq!(e.observe(WARD, true), AudioStep::Nothing);
        assert_eq!(e.observe(WARD, false), AudioStep::Resume);
        let mut fresh = AudioEdges::default();
        assert_eq!(fresh.observe(WARD, true), AudioStep::Suspend);
        assert_eq!(fresh.observe(1002, false), AudioStep::Resume);
        // A recovery pause thaws: resume the locked ward, once.
        assert_eq!(fresh.thawed(), vec![WARD]);
        assert!(fresh.thawed().is_empty());
        assert_eq!(fresh.observe(WARD, true), AudioStep::Suspend);
    }

    #[test]
    fn pactl_runs_as_the_ward_with_only_its_session_variables() {
        let c = pactl_invocation(WARD, 1001, &["list", "short", "sinks"]);
        assert_eq!(c.program, "/usr/bin/pactl");
        assert_eq!(c.args, ["list", "short", "sinks"]);
        assert_eq!(
            c.env,
            [
                ("XDG_RUNTIME_DIR".to_string(), "/run/user/1001".to_string()),
                (
                    "PULSE_SERVER".to_string(),
                    "unix:/run/user/1001/pulse/native".to_string()
                ),
            ]
        );
        assert_eq!(c.drop_to, Some((WARD, 1001)));
        let passwd = "root:x:0:0::/root:/bin/sh\nkid:x:1001:1050::/srv/k:/bin/sh\n";
        assert_eq!(primary_gid(passwd, 1001), Some(1050));
        assert_eq!(primary_gid(passwd, 7), None);
    }

    #[test]
    fn sinks_are_suspended_by_numeric_index() {
        assert_eq!(
            parse_sink_indices("47\talsa_output.pci\tPipeWire\ts32le 2ch 48000Hz\tRUNNING\n52\thdmi\tPipeWire\tx\tSUSPENDED\nnoise\n"),
            vec![47, 52]
        );
        let r = FakeRunner {
            calls: RefCell::new(Vec::new()),
            sinks: Some("47\ta\n52\tb\n"),
        };
        let deadline = Instant::now() + SUSPEND_BUDGET;
        assert_eq!(set_sinks_suspended(&r, WARD, 1001, true, deadline), 2);
        let calls = r.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1][calls[1].len() - 3..], ["suspend-sink", "47", "1"]);
        assert_eq!(calls[2][calls[2].len() - 3..], ["suspend-sink", "52", "1"]);
    }

    #[test]
    fn no_sound_server_is_a_quiet_no_op() {
        let r = FakeRunner {
            calls: RefCell::new(Vec::new()),
            sinks: None,
        };
        let deadline = Instant::now() + SUSPEND_BUDGET;
        assert_eq!(set_sinks_suspended(&r, WARD, 1001, false, deadline), 0);
        assert_eq!(r.calls.borrow().len(), 1);
    }

    #[test]
    fn a_past_deadline_stops_the_step() {
        let r = FakeRunner {
            calls: RefCell::new(Vec::new()),
            sinks: Some("1\ta\n2\tb\n"),
        };
        let deadline = Instant::now() - Duration::from_millis(1);
        assert_eq!(set_sinks_suspended(&r, WARD, 1001, true, deadline), 0);
        assert_eq!(r.calls.borrow().len(), 1);
    }

    fn sh(script: &str) -> Invocation {
        Invocation {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            drop_to: None,
        }
    }

    /// Whether `pid` has gone (or is only a zombie awaiting its reaper),
    /// waiting up to a second.
    fn gone(pid: u32) -> bool {
        for _ in 0..100 {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => return true,
                Ok(s) if crate::proc_facts::parse_stat(&s).is_some() && s.contains(") Z ") => {
                    return true
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        false
    }

    #[test]
    fn a_command_that_never_answers_is_killed_with_what_it_started() {
        let dir = FakeProc::new("hung");
        let file = dir.root().join("pid");
        let start = Instant::now();
        let cmd = sh(&format!(
            "sleep 30 & echo $! > '{}'; sleep 30",
            file.display()
        ));
        assert_eq!(run_bounded(&cmd, start + Duration::from_millis(300)), None);
        assert!(start.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(gone(pid), "the background child was left running");
    }

    #[test]
    fn a_command_that_leaves_its_pipe_held_does_not_hold_the_step() {
        let start = Instant::now();
        // Exits at once, leaving a child holding the output pipe.
        let out = run_bounded(&sh("sleep 30 & echo $!"), start + Duration::from_secs(5)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        let pid: u32 = out.trim().parse().unwrap();
        assert!(gone(pid), "the child holding the pipe was left running");
        assert_eq!(
            run_bounded(&sh("echo 3"), Instant::now() + Duration::from_secs(2)).as_deref(),
            Some("3\n")
        );
    }

    #[test]
    fn the_command_runs_with_no_new_privileges_as_the_ward() {
        let me = unsafe { (libc::geteuid(), libc::getegid()) };
        let mut cmd = sh("grep NoNewPrivs /proc/self/status");
        cmd.drop_to = Some(me);
        let out = run_bounded(&cmd, Instant::now() + Duration::from_secs(2)).unwrap();
        assert!(out.contains("NoNewPrivs:\t1"), "{out}");
        if me.0 != 0 {
            // Unprivileged, it cannot become anyone else: it does not run.
            cmd.drop_to = Some((me.0 + 1, me.1));
            assert_eq!(
                run_bounded(&cmd, Instant::now() + Duration::from_secs(2)),
                None
            );
        }
    }

    #[test]
    fn pcm_status_is_parsed() {
        let doc = "state: RUNNING\nowner_pid   : 2345\ntrigger_time: 1.0\n";
        assert_eq!(
            parse_pcm_status(doc),
            Some(("RUNNING".to_string(), Some(2345)))
        );
        assert_eq!(parse_pcm_status("closed\n"), None);
    }

    fn facts(pid: u32, uid: u32, cgroup: &str) -> ProcFacts {
        ProcFacts {
            pid,
            uids: [uid; 3],
            ppid: 1,
            start_time: 1,
            cgroup: Some(cgroup.to_string()),
            name: "pipewire".into(),
            loginuid: Some(uid),
        }
    }

    #[test]
    fn only_the_wards_root_installed_sound_server_is_killed() {
        let f = facts(5, WARD, SLICE);
        assert_eq!(
            judge_owner(&f, WARD, Some("/usr/bin/pipewire"), Some(0)),
            OwnerVerdict::Kill
        );
        assert_eq!(
            judge_owner(&f, WARD, Some("/usr/bin/pulseaudio"), Some(0)),
            OwnerVerdict::Kill
        );
        // A ward-owned binary, or another path, is only reported.
        assert_eq!(
            judge_owner(&f, WARD, Some("/usr/bin/pipewire"), Some(WARD)),
            OwnerVerdict::Report
        );
        assert_eq!(
            judge_owner(&f, WARD, Some("/var/tmp/pipewire"), Some(0)),
            OwnerVerdict::Report
        );
        // Another user's server, or one outside the slice, is not ours.
        let other = facts(6, 1002, "/user.slice/user-1002.slice/x");
        assert_eq!(
            judge_owner(&other, WARD, Some("/usr/bin/pipewire"), Some(0)),
            OwnerVerdict::Ignore
        );
        let system = facts(7, WARD, "/system.slice/pipewire.service");
        assert_eq!(
            judge_owner(&system, WARD, Some("/usr/bin/pipewire"), Some(0)),
            OwnerVerdict::Ignore
        );
        assert_eq!(
            judge_owner(&f, 0, Some("/usr/bin/pipewire"), Some(0)),
            OwnerVerdict::Ignore
        );
    }

    #[test]
    fn a_locked_tick_kills_the_running_owner_and_skips_closed_streams() {
        let p = FakeProc::new("audio");
        p.add(500, 1, WARD, SLICE, "pipewire");
        p.add(
            600,
            1,
            WARD,
            "/user.slice/user-1001.slice/session-2.scope",
            "game",
        );
        let asound = FakeProc::new("asound");
        let put = |rel: &str, body: &str| {
            let path = asound.root().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        put(
            "card0/pcm0p/sub0/status",
            "state: RUNNING\nowner_pid   : 500\n",
        );
        put("card0/pcm1p/sub0/status", "closed\n");
        put(
            "card1/pcm0c/sub0/status",
            "state: RUNNING\nowner_pid   : 600\n",
        );
        put(
            "card1/pcm3p/sub0/status",
            "state: RUNNING\nowner_pid   : 600\n",
        );
        let mut killed = Vec::new();
        let out = locked_tick(
            asound.root(),
            p.root(),
            WARD,
            |pid| {
                if pid == 500 {
                    (Some("/usr/bin/pipewire".into()), Some(0))
                } else {
                    (Some("/var/tmp/game".into()), Some(WARD))
                }
            },
            |f| {
                killed.push(f.pid);
                true
            },
        );
        assert_eq!(killed, vec![500]);
        assert_eq!(out.len(), 2);
        // The stream's owner may be a thread of the server: its process is
        // the one judged and killed.
        p.add_thread(501, 500);
        put(
            "card0/pcm0p/sub0/status",
            "state: RUNNING\nowner_pid   : 501\n",
        );
        let mut killed = Vec::new();
        locked_tick(
            asound.root(),
            p.root(),
            WARD,
            |pid| {
                if pid == 500 {
                    (Some("/usr/bin/pipewire".into()), Some(0))
                } else {
                    (None, None)
                }
            },
            |f| {
                killed.push(f.pid);
                true
            },
        );
        assert_eq!(killed, vec![500]);
        assert!(out
            .iter()
            .any(|(v, f, _)| *v == OwnerVerdict::Report && f.pid == 600));
    }
}

//! A locked ward's logins on other consoles.
//!
//! While no lock holds the input, VT switching stays on so an administrator
//! can always reach a text console. That must not give the ward a way round
//! the lock: every locked tick, each local login session of a locked ward
//! that is not a desktop on one of the machine's X servers (where the lock is
//! drawn) is ended, and the display is brought back to the lock if it was
//! showing one. Remote (ssh) sessions are left to the slice freeze; another
//! user's sessions, the desktop sessions and the ward's user manager (not a
//! login session) are never touched.
//!
//! The pure choice is here and unit-tested; `loginctl` and the console
//! switch are driven from the runtime.

use std::path::{Path, PathBuf};

/// One logind session as `loginctl show-session` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFacts {
    pub id: String,
    pub uid: Option<u32>,
    pub remote: bool,
    pub class: String,
    pub kind: String,
    pub seat: String,
    pub tty: String,
    pub vtnr: u32,
    pub scope: String,
}

/// The `show-session` properties [`parse_show_session`] reads.
pub const PROPERTIES: &[&str] = &[
    "Id", "User", "Remote", "Class", "Type", "Seat", "TTY", "VTNr", "Scope",
];

/// Parse `loginctl show-session <ids…> -p …` output: one `Key=Value` block
/// per session, blocks separated by a blank line.
pub fn parse_show_session(out: &str) -> Vec<SessionFacts> {
    let mut all = Vec::new();
    let mut cur: Option<SessionFacts> = None;
    for line in out.lines().chain(std::iter::once("")) {
        let line = line.trim();
        if line.is_empty() {
            if let Some(s) = cur.take() {
                if !s.id.is_empty() {
                    all.push(s);
                }
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let s = cur.get_or_insert_with(SessionFacts::default);
        match k {
            "Id" => s.id = v.to_string(),
            "User" => s.uid = v.parse().ok(),
            "Remote" => s.remote = v == "yes",
            "Class" => s.class = v.to_string(),
            "Type" => s.kind = v.to_string(),
            "Seat" => s.seat = v.to_string(),
            "TTY" => s.tty = v.to_string(),
            "VTNr" => s.vtnr = v.parse().unwrap_or(0),
            "Scope" => s.scope = v.to_string(),
            _ => {}
        }
    }
    all
}

fn graphical(kind: &str) -> bool {
    matches!(kind, "x11" | "wayland" | "mir")
}

/// The sessions of `ward` to end: their own, local (a seat or a terminal),
/// not remote, a login (class `user…`, so never a greeter or the user
/// manager), and not a graphical session on a VT a trusted X server runs
/// (frozen, and the lock follows whichever of those is in front). With no X
/// server known, every graphical session is spared rather than risk ending
/// the one the lock is drawn on.
pub fn sessions_to_end<'a>(
    sessions: &'a [SessionFacts],
    ward: u32,
    x_vts: &[u32],
) -> Vec<&'a SessionFacts> {
    sessions
        .iter()
        .filter(|s| s.uid == Some(ward))
        .filter(|s| !s.remote)
        .filter(|s| s.class.starts_with("user"))
        .filter(|s| !s.seat.is_empty() || !s.tty.is_empty() || s.vtnr > 0)
        .filter(|s| !(graphical(&s.kind) && (x_vts.is_empty() || x_vts.contains(&s.vtnr))))
        .collect()
}

/// The `cgroup.kill` file of a ward's session scope, or `None` for a scope
/// name that is not a plain `session-<id>.scope` of that session.
pub fn scope_kill_path(cgroup_root: &Path, uid: u32, s: &SessionFacts) -> Option<PathBuf> {
    let id = s.scope.strip_prefix("session-")?.strip_suffix(".scope")?;
    if id != s.id || id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(
        cgroup_root
            .join("user.slice")
            .join(format!("user-{uid}.slice"))
            .join(&s.scope)
            .join("cgroup.kill"),
    )
}

/// SIGKILL every process in the session's scope. `cgroup.kill` reaches
/// tasks in a frozen cgroup, which a polite terminate would not; without it
/// (older kernels) each pid in `cgroup.procs` gets SIGKILL instead.
pub fn end_session(cgroup_root: &Path, uid: u32, s: &SessionFacts) -> std::io::Result<()> {
    let kill = scope_kill_path(cgroup_root, uid, s).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "unexpected scope name")
    })?;
    match std::fs::write(&kill, "1") {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let procs = kill.with_file_name("cgroup.procs");
            let list = std::fs::read_to_string(&procs)?;
            for pid in list.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
                // SAFETY: kill(2) on a pid read from the ward's own scope.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Where to send the display after ending sessions: back to the lock's VT
/// (else the first X server's) only when the console in front was one of
/// the ended sessions. Someone else's console is left alone.
pub fn bring_back_to(
    foreground: Option<u32>,
    ended_vts: &[u32],
    display_vt: Option<u32>,
    xorg_vts: &[u32],
) -> Option<u32> {
    let fg = foreground?;
    if !ended_vts.contains(&fg) {
        return None;
    }
    display_vt
        .or_else(|| xorg_vts.first().copied())
        .filter(|vt| *vt != fg)
}

/// A console name from `/sys/class/tty/tty0/active` ("tty3") as a VT number.
pub fn vt_of_tty(name: &str) -> Option<u32> {
    name.trim().strip_prefix("tty")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, uid: u32, kind: &str, seat: &str, tty: &str, vt: u32) -> SessionFacts {
        SessionFacts {
            id: id.into(),
            uid: Some(uid),
            remote: false,
            class: "user".into(),
            kind: kind.into(),
            seat: seat.into(),
            tty: tty.into(),
            vtnr: vt,
            scope: format!("session-{id}.scope"),
        }
    }

    #[test]
    fn show_session_blocks_are_parsed() {
        let out = "Id=c2\nUser=1002\nRemote=no\nClass=user\nType=x11\nSeat=seat0\nTTY=\nVTNr=7\nScope=session-c2.scope\n\nId=11\nUser=1002\nRemote=no\nClass=user\nType=tty\nSeat=seat0\nTTY=tty3\nVTNr=3\nScope=session-11.scope\n";
        let all = parse_show_session(out);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], s("c2", 1002, "x11", "seat0", "", 7));
        assert_eq!(all[1], s("11", 1002, "tty", "seat0", "tty3", 3));
        assert!(parse_show_session("").is_empty());
    }

    #[test]
    fn a_wards_console_login_is_ended_and_their_display_session_kept() {
        let all = vec![
            s("c2", 1002, "x11", "seat0", "", 7),
            s("11", 1002, "tty", "seat0", "tty3", 3),
        ];
        let end = sessions_to_end(&all, 1002, &[7]);
        assert_eq!(end.len(), 1);
        assert_eq!(end[0].id, "11");
    }

    #[test]
    fn other_users_remote_logins_and_non_logins_are_never_ended() {
        let mut ssh = s("20", 1002, "tty", "", "pts/0", 0);
        ssh.remote = true;
        let mut greeter = s("c1", 1002, "x11", "seat0", "", 8);
        greeter.class = "greeter".into();
        let mut manager = s("30", 1002, "unspecified", "", "", 0);
        manager.class = "manager".into();
        let all = vec![
            s("12", 1000, "tty", "seat0", "tty3", 3), // the administrator
            ssh,
            greeter,
            manager,
        ];
        assert!(sessions_to_end(&all, 1002, &[7]).is_empty());
    }

    #[test]
    fn graphical_logins_on_an_x_server_are_spared_and_others_ended() {
        let all = vec![
            s("c2", 1002, "x11", "seat0", "", 7),
            s("c5", 1002, "x11", "seat0", "", 8),
            s("c6", 1002, "x11", "seat0", "", 9),
            s("11", 1002, "tty", "seat0", "tty3", 3),
        ];
        let ids = |v: Vec<&SessionFacts>| v.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        // vt9 has no trusted X server behind it.
        assert_eq!(ids(sessions_to_end(&all, 1002, &[7, 8])), vec!["c6", "11"]);
        // No X server known at all: only the text login goes.
        assert_eq!(ids(sessions_to_end(&all, 1002, &[])), vec!["11"]);
    }

    #[test]
    fn only_a_plain_session_scope_of_that_session_is_killed() {
        let root = Path::new("/sys/fs/cgroup");
        let ok = s("11", 1002, "tty", "seat0", "tty3", 3);
        assert_eq!(
            scope_kill_path(root, 1002, &ok),
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1002.slice/session-11.scope/cgroup.kill"
            ))
        );
        for bad in [
            "user@1002.service",
            "session-12.scope",
            "session-../x.scope",
            "session-11.scope/..",
            "",
        ] {
            let mut b = ok.clone();
            b.scope = bad.into();
            assert_eq!(scope_kill_path(root, 1002, &b), None, "{bad}");
        }
    }

    #[test]
    fn ending_a_session_writes_cgroup_kill() {
        let dir = std::env::temp_dir().join(format!("charter-ws-{}", std::process::id()));
        let scope = dir.join("user.slice/user-1002.slice/session-11.scope");
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(scope.join("cgroup.kill"), "").unwrap();
        end_session(&dir, 1002, &s("11", 1002, "tty", "seat0", "tty3", 3)).unwrap();
        assert_eq!(
            std::fs::read_to_string(scope.join("cgroup.kill")).unwrap(),
            "1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_display_comes_back_only_from_an_ended_console() {
        assert_eq!(bring_back_to(Some(3), &[3], Some(7), &[7]), Some(7));
        assert_eq!(bring_back_to(Some(3), &[3], None, &[8, 7]), Some(8));
        // Someone else's console in front: left there.
        assert_eq!(bring_back_to(Some(4), &[3], Some(7), &[7]), None);
        assert_eq!(bring_back_to(None, &[3], Some(7), &[7]), None);
        assert_eq!(bring_back_to(Some(3), &[3], None, &[]), None);
        assert_eq!(vt_of_tty("tty3\n"), Some(3));
        assert_eq!(vt_of_tty("ttyS0"), None);
    }
}

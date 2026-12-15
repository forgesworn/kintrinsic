//! Follow-through for the per-app sweep's SIGTERM. An ignored SIGTERM
//! survives `execve` (`env --ignore-signal=TERM`), so a blocked app could
//! carry on while the journal said it was terminated. Each process asked to
//! close is remembered by pid and start time; if the sweep still finds it two
//! ticks later it is SIGKILLed through a pidfd. It is reported closed only
//! once it has actually gone.

use crate::proc_facts::{self, ProcFacts};
use std::collections::BTreeMap;
use std::path::Path;

/// Ticks a process may outlive its SIGTERM before it is killed.
pub const GRACE_TICKS: u8 = 2;

struct Pending {
    facts: ProcFacts,
    uid: u32,
    pkg: String,
    ticks: u8,
}

/// What happened to a process the sweep asked to close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    /// It has gone.
    Closed { uid: u32, pkg: String, pid: u32 },
    /// It ignored SIGTERM and was sent SIGKILL.
    Killed { uid: u32, pkg: String, pid: u32 },
}

#[derive(Default)]
pub struct TermWatch {
    pending: BTreeMap<u32, Pending>,
}

impl TermWatch {
    /// Feed one tick's SIGTERMs (`(uid, pkg, pid)`; empty when no sweep ran).
    /// A process is escalated only while the sweep keeps finding it, so one
    /// whose rule has lifted is let be.
    pub fn tick(
        &mut self,
        root: &Path,
        sent: &[(u32, String, u32)],
        mut kill: impl FnMut(&ProcFacts) -> bool,
    ) -> Vec<TermEvent> {
        let mut events = Vec::new();
        let mut next = BTreeMap::new();
        for (uid, pkg, pid) in sent {
            let now = proc_facts::read_facts(root, *pid);
            let prev = self.pending.remove(pid);
            let Some(now) = now else {
                events.push(TermEvent::Closed {
                    uid: *uid,
                    pkg: pkg.clone(),
                    pid: *pid,
                });
                continue;
            };
            let mut entry = match prev {
                Some(p) if p.facts.start_time == now.start_time => p,
                other => {
                    // The pid was reused: the one asked to close has gone.
                    if let Some(old) = other {
                        events.push(TermEvent::Closed {
                            uid: old.uid,
                            pkg: old.pkg,
                            pid: *pid,
                        });
                    }
                    Pending {
                        facts: now,
                        uid: *uid,
                        pkg: pkg.clone(),
                        ticks: 0,
                    }
                }
            };
            if entry.ticks >= GRACE_TICKS {
                if kill(&entry.facts) {
                    events.push(TermEvent::Killed {
                        uid: entry.uid,
                        pkg: entry.pkg.clone(),
                        pid: *pid,
                    });
                }
            } else {
                entry.ticks += 1;
            }
            next.insert(*pid, entry);
        }
        // Anything not found again this tick: closed if gone, else no longer
        // a target (its rule lifted) and simply forgotten.
        for (pid, p) in std::mem::take(&mut self.pending) {
            let gone = proc_facts::read_facts(root, pid)
                .is_none_or(|f| f.start_time != p.facts.start_time);
            if gone {
                events.push(TermEvent::Closed {
                    uid: p.uid,
                    pkg: p.pkg,
                    pid,
                });
            }
        }
        self.pending = next;
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_facts::fake::FakeProc;

    fn sent(pid: u32) -> Vec<(u32, String, u32)> {
        vec![(1001, "steam".to_string(), pid)]
    }

    #[test]
    fn an_app_ignoring_sigterm_is_killed_two_ticks_later() {
        let p = FakeProc::new("termwatch");
        p.add(300, 1, 1001, "/user.slice/user-1001.slice/s.scope", "steam");
        let mut w = TermWatch::default();
        let kills = std::cell::RefCell::new(Vec::new());
        let mut k = |f: &ProcFacts| {
            kills.borrow_mut().push(f.pid);
            true
        };
        assert!(w.tick(p.root(), &sent(300), &mut k).is_empty());
        assert!(w.tick(p.root(), &sent(300), &mut k).is_empty());
        let ev = w.tick(p.root(), &sent(300), &mut k);
        assert_eq!(
            ev,
            vec![TermEvent::Killed {
                uid: 1001,
                pkg: "steam".into(),
                pid: 300
            }]
        );
        assert_eq!(*kills.borrow(), vec![300]);
        // Gone at last: reported closed, once.
        std::fs::remove_dir_all(p.root().join("300")).unwrap();
        let ev = w.tick(p.root(), &[], &mut k);
        assert_eq!(
            ev,
            vec![TermEvent::Closed {
                uid: 1001,
                pkg: "steam".into(),
                pid: 300
            }]
        );
        assert!(w.tick(p.root(), &[], &mut k).is_empty());
    }

    #[test]
    fn an_app_that_closes_is_reported_closed_and_never_killed() {
        let p = FakeProc::new("termwatch-closes");
        p.add(301, 1, 1001, "/user.slice/user-1001.slice/s.scope", "steam");
        let mut w = TermWatch::default();
        let mut k = |_: &ProcFacts| -> bool { panic!("must not kill") };
        assert!(w.tick(p.root(), &sent(301), &mut k).is_empty());
        std::fs::remove_dir_all(p.root().join("301")).unwrap();
        let ev = w.tick(p.root(), &[], &mut k);
        assert!(matches!(
            ev.as_slice(),
            [TermEvent::Closed { pid: 301, .. }]
        ));
    }

    #[test]
    fn a_lifted_rule_or_a_reused_pid_is_not_escalated() {
        let p = FakeProc::new("termwatch-lift");
        p.add(302, 1, 1001, "/user.slice/user-1001.slice/s.scope", "steam");
        let mut w = TermWatch::default();
        let mut k = |_: &ProcFacts| -> bool { panic!("must not kill") };
        w.tick(p.root(), &sent(302), &mut k);
        w.tick(p.root(), &sent(302), &mut k);
        // The rule lifts: the sweep stops finding it, and it is let be.
        assert!(w.tick(p.root(), &[], &mut k).is_empty());
        // A new process on the same pid starts its grace afresh.
        w.tick(p.root(), &sent(302), &mut k);
        w.tick(p.root(), &sent(302), &mut k);
        let stat = p.root().join("302/stat");
        let body = std::fs::read_to_string(&stat)
            .unwrap()
            .replace(" 1302\n", " 9999\n");
        std::fs::write(&stat, body).unwrap();
        let ev = w.tick(p.root(), &sent(302), &mut k);
        assert!(matches!(
            ev.as_slice(),
            [TermEvent::Closed { pid: 302, .. }]
        ));
    }
}

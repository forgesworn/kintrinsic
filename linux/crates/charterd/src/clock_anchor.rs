//! NTP-synchronised is not proof the time is right: whoever controls the
//! network can answer the NTP query, and timesyncd steps the clock to any
//! answer. So the wall clock is also compared with `CLOCK_BOOTTIME`, which
//! nothing outside the kernel can step: their difference only changes when
//! the wall clock is stepped. A forward step of more than
//! [`JUMP_LIMIT_SECS`] since the start of this boot makes the clock untrusted
//! for the usage ledgers, even while synchronised, so a fake midnight's
//! counters stay in the pre-roll chain instead of being dropped.
//!
//! The anchor (wall − boottime) is persisted with the boot id, so a daemon
//! restart does not forget it, and it ratchets down when the clock steps
//! back. Untrusted only keeps the ledger's high-water mark; it never locks.
//!
//! Residual: a machine whose firmware clock is behind at boot, corrected
//! forward by NTP, counts as stepped for the rest of that boot (its ledgers
//! simply keep the untrusted behaviour until the next boot). A step made
//! before the daemon's first tick of a boot is not seen.

use serde::{Deserialize, Serialize};

/// The largest forward step (seconds) since boot still taken as genuine.
pub const JUMP_LIMIT_SECS: i64 = 300;

/// Where the anchor is kept.
pub const ANCHOR_PATH: &str = "/var/lib/charter/clock-anchor.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub boot_id: String,
    /// The lowest `wall - boottime` seen this boot, in seconds.
    pub skew: i64,
}

/// One reading's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The anchor to keep (and persist if it changed).
    pub anchor: Anchor,
    /// Seconds the wall clock has been stepped forward since the anchor.
    pub stepped_forward: i64,
}

impl Verdict {
    pub fn jumped(&self) -> bool {
        self.stepped_forward > JUMP_LIMIT_SECS
    }
}

/// Judge a reading against the anchor. A missing anchor, or one from another
/// boot, starts afresh at this reading. Pure.
pub fn judge(anchor: Option<&Anchor>, boot_id: &str, wall: i64, boottime: i64) -> Verdict {
    let skew = wall - boottime;
    let base = match anchor {
        Some(a) if a.boot_id == boot_id => a.skew.min(skew),
        _ => skew,
    };
    Verdict {
        anchor: Anchor {
            boot_id: boot_id.to_string(),
            skew: base,
        },
        stepped_forward: skew - base,
    }
}

/// Seconds since boot, suspend included.
pub fn boottime_secs() -> Option<i64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out-pointer to a local timespec.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    (rc == 0).then_some(ts.tv_sec)
}

/// The kernel's id for this boot.
pub fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Tracks the anchor across ticks, loading and saving it at `path`.
pub struct ClockGuard {
    path: String,
    anchor: Option<Anchor>,
    jumped: bool,
}

impl ClockGuard {
    pub fn load(path: &str) -> Self {
        let anchor = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        ClockGuard {
            path: path.to_string(),
            anchor,
            jumped: false,
        }
    }

    /// Feed this tick's wall clock. Returns whether the clock has been
    /// stepped forward past the limit, and a line to log when that changes.
    /// No boot id or boottime reading leaves the clock as it was judged.
    pub fn observe(&mut self, wall: i64) -> (bool, Option<String>) {
        let (Some(boot), Some(bt)) = (boot_id(), boottime_secs()) else {
            return (self.jumped, None);
        };
        self.observe_with(&boot, wall, bt)
    }

    pub fn observe_with(&mut self, boot: &str, wall: i64, boottime: i64) -> (bool, Option<String>) {
        let v = judge(self.anchor.as_ref(), boot, wall, boottime);
        if self.anchor.as_ref() != Some(&v.anchor) {
            if let Ok(bytes) = serde_json::to_vec(&v.anchor) {
                let _ = crate::atomic_file::atomic_write(&self.path, &bytes, 0o600);
            }
            self.anchor = Some(v.anchor.clone());
        }
        let jumped = v.jumped();
        let line = (jumped != self.jumped).then(|| {
            if jumped {
                format!(
                    "charterd: the wall clock has been stepped {}s forward since boot; not \
                     trusting it for usage, even though it reports synchronised",
                    v.stepped_forward
                )
            } else {
                "charterd: the wall clock is back within reach of its boot reading; trusting \
                 it again"
                    .to_string()
            }
        });
        self.jumped = jumped;
        (jumped, line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_forward_step_within_a_boot_is_untrusted() {
        let a = judge(None, "b1", 1_000_000, 100).anchor;
        // Ten minutes of real time: wall and boottime move together.
        let v = judge(Some(&a), "b1", 1_000_600, 700);
        assert_eq!(v.stepped_forward, 0);
        assert!(!v.jumped());
        // A rogue NTP answer: a day ahead.
        let v = judge(Some(&a), "b1", 1_086_400 + 600, 700);
        assert!(v.jumped());
        // Small steps are genuine corrections.
        let v = judge(Some(&a), "b1", 1_000_600 + JUMP_LIMIT_SECS, 700);
        assert!(!v.jumped());
    }

    #[test]
    fn stepping_back_lowers_the_anchor_so_a_return_trip_is_caught() {
        let a = judge(None, "b1", 1_000_000, 100).anchor;
        let back = judge(Some(&a), "b1", 1_000_000 - 3600, 200);
        assert!(!back.jumped());
        let a = back.anchor;
        let fwd = judge(Some(&a), "b1", 1_000_000 + 400, 300);
        assert!(fwd.jumped());
    }

    #[test]
    fn a_new_boot_starts_a_new_anchor() {
        let a = judge(None, "b1", 1_000_000, 100).anchor;
        let v = judge(Some(&a), "b2", 2_000_000, 50);
        assert!(!v.jumped());
        assert_eq!(v.anchor.boot_id, "b2");
    }

    #[test]
    fn the_guard_persists_its_anchor_and_reports_changes_once() {
        let dir = std::env::temp_dir().join(format!("charterd-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("anchor.json").to_string_lossy().into_owned();
        let mut g = ClockGuard::load(&path);
        assert_eq!(g.observe_with("b1", 1_000_000, 100), (false, None));
        // A restarted daemon in the same boot still sees the step.
        let mut g = ClockGuard::load(&path);
        let (jumped, line) = g.observe_with("b1", 1_090_000, 200);
        assert!(jumped);
        assert!(line.is_some());
        assert_eq!(g.observe_with("b1", 1_090_010, 210), (true, None));
        let (jumped, line) = g.observe_with("b1", 1_000_200, 300);
        assert!(!jumped);
        assert!(line.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

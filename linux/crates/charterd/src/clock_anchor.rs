//! NTP-synchronised is not proof the time is right: whoever controls the
//! network can answer the NTP query, and timesyncd steps the clock to any
//! answer. So the wall clock is also compared with `CLOCK_BOOTTIME`, which
//! nothing outside the kernel can step: their difference only changes when
//! the wall clock is stepped. A forward step of more than
//! [`JUMP_LIMIT_SECS`] within a boot makes the clock untrusted for the usage
//! ledgers, even while synchronised, so a fake midnight's counters stay in
//! the pre-roll chain instead of being dropped.
//!
//! The step is persisted with the anchor (wall − boottime, kept per boot id)
//! and outlives a reboot, so rebooting at the fake time does not make it
//! trusted. Within the boot that saw it, it is forgotten once the clock is
//! back within reach of its pre-step reading. In a later boot nothing says how
//! long the machine was off, so a clock earlier than the step's target is
//! trusted (the ledgers move their day back and merge what was spent either
//! side) but the step stays OPEN: the return may be only part of the way, so
//! the ledgers keep what they set aside for earlier days
//! ([`ClockGuard::step_open`]). Either way it is forgotten after
//! [`TRUST_AFTER_SECS`] of synchronised running time since the step, added
//! up across boots (suspend not counted). Untrusted only keeps the ledger's
//! high-water mark and its pre-roll chain; it never locks, and a day still
//! rolls at midnight.
//!
//! Residuals: an honest large correction forward after boot (a dead firmware
//! battery set right by NTP) keeps the ledgers untrusted for that day of
//! running time. A step made before the daemon's first tick of a boot, or in
//! the firmware while the machine is off, is not seen.

use serde::{Deserialize, Serialize};

/// The largest forward step (seconds) within a boot still taken as genuine.
pub const JUMP_LIMIT_SECS: i64 = 300;

/// Synchronised running time after which a step is no longer held against
/// the clock.
pub const TRUST_AFTER_SECS: i64 = 24 * 3600;

/// The most running time one observation may add: more is a suspend.
const MAX_TICK_SECS: i64 = 60;

/// Where the anchor is kept.
pub const ANCHOR_PATH: &str = "/var/lib/charter/clock-anchor.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub boot_id: String,
    /// The lowest `wall - boottime` seen this boot, in seconds.
    pub skew: i64,
    /// A forward step not yet known to be undone, nor outlived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<Jump>,
}

impl Anchor {
    /// Whether a forward step is held against the clock.
    pub fn held(&self) -> bool {
        self.jump.as_ref().is_some_and(|j| j.held)
    }
}

/// A forward step of the wall clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jump {
    /// The wall clock just before the step.
    pub before: i64,
    /// The wall clock just after it: the step's target.
    pub after: i64,
    /// The boot that saw the latest step.
    pub boot_id: String,
    /// Whether a reboot has happened since the step was first seen.
    pub crossed_boot: bool,
    /// Whether the step is held against the clock now. `false` once a later
    /// boot's clock reads earlier than `after`; the step itself stays.
    #[serde(default = "yes")]
    pub held: bool,
    /// The largest step seen in `boot_id`, against that boot's anchor.
    pub size: i64,
    /// Synchronised running seconds since the latest step, across boots.
    pub synced_secs: i64,
}

fn yes() -> bool {
    true
}

/// One reading of the clocks.
#[derive(Debug, Clone, Copy)]
pub struct Reading<'a> {
    pub boot_id: &'a str,
    pub wall: i64,
    pub boottime: i64,
    /// Whether the kernel reports the clock NTP-synchronised.
    pub synced: bool,
    /// Running seconds since the previous reading in this daemon (0 for the
    /// first).
    pub ran: i64,
}

/// The anchor after `r`. A missing anchor starts afresh; one from another
/// boot starts a new anchor but keeps its step. Pure.
pub fn judge(prev: Option<&Anchor>, r: Reading<'_>) -> Anchor {
    let skew = r.wall - r.boottime;
    let (mut base, mut jump) = match prev {
        Some(a) if a.boot_id == r.boot_id => (a.skew.min(skew), a.jump.clone()),
        Some(a) => (
            skew,
            a.jump.clone().map(|mut j| {
                j.crossed_boot |= j.boot_id != r.boot_id;
                j
            }),
        ),
        None => (skew, None),
    };
    let stepped = skew - base;
    if stepped > JUMP_LIMIT_SECS {
        match jump.as_mut() {
            None => {
                jump = Some(Jump {
                    before: r.wall - stepped,
                    after: r.wall,
                    boot_id: r.boot_id.to_string(),
                    crossed_boot: false,
                    held: true,
                    size: stepped,
                    synced_secs: 0,
                })
            }
            // A further step, or a first one in a later boot: the running
            // time starts again; the target stays the first.
            Some(j) if j.boot_id != r.boot_id || stepped > j.size + JUMP_LIMIT_SECS => {
                j.boot_id = r.boot_id.to_string();
                j.size = stepped;
                j.synced_secs = 0;
            }
            Some(_) => {}
        }
    }
    if let Some(j) = jump.as_mut() {
        if r.synced {
            j.synced_secs = j.synced_secs.saturating_add(r.ran.clamp(0, MAX_TICK_SECS));
        }
    }
    let stepped_now = stepped > JUMP_LIMIT_SECS;
    if let Some(j) = jump.as_mut() {
        j.held = stepped_now || r.wall >= j.after;
    }
    let returned = jump
        .as_ref()
        .is_some_and(|j| !j.crossed_boot && !stepped_now);
    let outlived = jump
        .as_ref()
        .is_some_and(|j| j.synced_secs >= TRUST_AFTER_SECS);
    if returned || outlived {
        jump = None;
        // Measure any later step from here.
        base = skew;
    }
    Anchor {
        boot_id: r.boot_id.to_string(),
        skew: base,
        jump,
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
    /// What is on disk, to save only real changes (and the running time
    /// once a minute).
    saved: Option<Anchor>,
    last_boottime: Option<(String, i64)>,
    untrusted: bool,
}

impl ClockGuard {
    pub fn load(path: &str) -> Self {
        let anchor: Option<Anchor> = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        ClockGuard {
            path: path.to_string(),
            untrusted: anchor.as_ref().is_some_and(Anchor::held),
            saved: anchor.clone(),
            anchor,
            last_boottime: None,
        }
    }

    /// Feed this tick's wall clock and whether the kernel reports it
    /// synchronised. Returns whether a forward step is held against the
    /// clock, and a line to log when that changes. No boot id or boottime
    /// reading leaves the clock as it was judged.
    pub fn observe(&mut self, wall: i64, synced: bool) -> (bool, Option<String>) {
        let (Some(boot), Some(bt)) = (boot_id(), boottime_secs()) else {
            return (self.untrusted, None);
        };
        self.observe_with(&boot, wall, bt, synced)
    }

    pub fn observe_with(
        &mut self,
        boot: &str,
        wall: i64,
        boottime: i64,
        synced: bool,
    ) -> (bool, Option<String>) {
        let ran = match &self.last_boottime {
            Some((b, prev)) if b == boot => boottime - prev,
            _ => 0,
        };
        self.last_boottime = Some((boot.to_string(), boottime));
        let next = judge(
            self.anchor.as_ref(),
            Reading {
                boot_id: boot,
                wall,
                boottime,
                synced,
                ran,
            },
        );
        if self.should_save(&next) {
            if let Ok(bytes) = serde_json::to_vec(&next) {
                if crate::atomic_file::atomic_write(&self.path, &bytes, 0o600).is_ok() {
                    self.saved = Some(next.clone());
                }
            }
        }
        let untrusted = next.held();
        let line = (untrusted != self.untrusted).then(|| {
            if untrusted {
                format!(
                    "charterd: the wall clock has been stepped {}s forward; not trusting it for \
                     usage, even though it may report synchronised",
                    next.jump.as_ref().map_or(0, |j| j.size)
                )
            } else {
                "charterd: the wall clock has come back from its forward step (or outlived it); \
                 trusting it again"
                    .to_string()
            }
        });
        self.anchor = Some(next);
        self.untrusted = untrusted;
        (untrusted, line)
    }

    /// Whether a forward step may still be only partly undone, so the ledgers
    /// must keep what they set aside for earlier days.
    pub fn step_open(&self) -> bool {
        self.anchor.as_ref().is_some_and(|a| a.jump.is_some())
    }

    fn should_save(&self, next: &Anchor) -> bool {
        let Some(saved) = &self.saved else {
            return true;
        };
        let strip = |a: &Anchor| {
            let mut a = a.clone();
            if let Some(j) = a.jump.as_mut() {
                j.synced_secs = 0;
            }
            a
        };
        if strip(saved) != strip(next) {
            return true;
        }
        let secs = |a: &Anchor| a.jump.as_ref().map_or(0, |j| j.synced_secs);
        secs(next) - secs(saved) >= 60
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(boot: &str, wall: i64, boottime: i64) -> Reading<'_> {
        Reading {
            boot_id: boot,
            wall,
            boottime,
            synced: true,
            ran: 0,
        }
    }

    fn jumped(a: &Anchor) -> bool {
        a.jump.is_some()
    }

    #[test]
    fn a_big_forward_step_within_a_boot_is_untrusted() {
        let a = judge(None, read("b1", 1_000_000, 100));
        // Ten minutes of real time: wall and boottime move together.
        let b = judge(Some(&a), read("b1", 1_000_600, 700));
        assert!(!jumped(&b));
        // Small steps are genuine corrections.
        let c = judge(Some(&a), read("b1", 1_000_600 + JUMP_LIMIT_SECS, 700));
        assert!(!jumped(&c));
        // A rogue NTP answer: a day ahead.
        let d = judge(Some(&a), read("b1", 1_086_400 + 600, 700));
        let j = d.jump.clone().unwrap();
        assert_eq!((j.before, j.after), (1_000_600, 1_087_000));
        // Coming back within reach of the pre-step reading clears it.
        let e = judge(Some(&d), read("b1", 1_000_700, 800));
        assert!(!jumped(&e));
    }

    #[test]
    fn stepping_back_lowers_the_anchor_so_a_return_trip_is_caught() {
        let a = judge(None, read("b1", 1_000_000, 100));
        let back = judge(Some(&a), read("b1", 1_000_000 - 3600, 200));
        assert!(!jumped(&back));
        let fwd = judge(Some(&back), read("b1", 1_000_000 + 400, 300));
        assert!(jumped(&fwd));
    }

    #[test]
    fn a_reboot_at_the_fake_time_keeps_the_step() {
        let a = judge(None, read("b1", 1_000_000, 100));
        let fake = judge(Some(&a), read("b1", 1_090_000, 200));
        assert!(jumped(&fake));
        // The new boot starts at the fake time: no step of its own, but the
        // old one is still held against the clock.
        let b2 = judge(Some(&fake), read("b2", 1_090_100, 20));
        assert!(jumped(&b2));
        assert!(b2.jump.as_ref().unwrap().crossed_boot);
        // Still ahead of the target: held.
        let b2 = judge(Some(&b2), read("b2", 1_091_000, 920));
        assert!(jumped(&b2));
        assert!(b2.held());
        // Earlier than the target again: trusted, but perhaps only part of
        // the way back, so the step stays open.
        let back = judge(Some(&b2), read("b2", 1_000_500, 1000));
        assert!(!back.held());
        assert!(jumped(&back));
        assert_eq!(back.skew, 1_000_500 - 1000);
        // Forward again, even short of the old target: held again.
        let again = judge(Some(&back), read("b2", 1_050_000, 1100));
        assert!(again.held());
    }

    #[test]
    fn a_step_is_outlived_after_a_day_of_synchronised_running() {
        let a = judge(None, read("b1", 1_000_000, 100));
        let mut cur = judge(Some(&a), read("b1", 2_000_000, 160));
        assert!(jumped(&cur));
        let mut bt = 160;
        // Unsynchronised time counts for nothing, and a suspend for a tick.
        for synced in [false, true] {
            bt += 3600;
            let mut r = read("b1", 2_000_000 + bt, bt);
            r.synced = synced;
            r.ran = 3600;
            cur = judge(Some(&cur), r);
        }
        assert_eq!(cur.jump.as_ref().unwrap().synced_secs, MAX_TICK_SECS);
        // Half a day in this boot, the rest after a reboot.
        let mut boot = "b1";
        let mut ticks: i64 = 0;
        while jumped(&cur) {
            ticks += 1;
            if ticks == TRUST_AFTER_SECS / 2 / MAX_TICK_SECS {
                boot = "b2";
                bt = 0;
            }
            bt += MAX_TICK_SECS;
            let mut r = read(boot, 2_100_000 + ticks * 60, bt);
            r.ran = MAX_TICK_SECS;
            cur = judge(Some(&cur), r);
        }
        assert!(ticks * MAX_TICK_SECS >= TRUST_AFTER_SECS - 2 * MAX_TICK_SECS);
        // And a later step is measured afresh.
        let r = read(boot, 2_100_000 + ticks * 60 + 3600, bt + 1);
        assert!(jumped(&judge(Some(&cur), r)));
    }

    #[test]
    fn a_further_step_in_a_later_boot_restarts_the_running_time() {
        let a = judge(None, read("b1", 1_000_000, 100));
        let mut j = judge(Some(&a), read("b1", 1_090_000, 200));
        j.jump.as_mut().unwrap().synced_secs = TRUST_AFTER_SECS - 10;
        let b2 = judge(Some(&j), read("b2", 1_090_100, 20));
        let b2 = judge(Some(&b2), read("b2", 1_200_000, 30));
        let jump = b2.jump.unwrap();
        assert_eq!(jump.synced_secs, 0);
        assert_eq!(jump.after, 1_090_000);
        assert!(jump.crossed_boot);
    }

    #[test]
    fn an_old_anchor_file_still_loads() {
        let a: Anchor = serde_json::from_str(r#"{"boot_id":"b1","skew":5}"#).unwrap();
        assert_eq!(a.jump, None);
    }

    fn temp_path(tag: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("charterd-clock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("anchor.json").to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn the_guard_persists_its_anchor_and_reports_changes_once() {
        let (dir, path) = temp_path("persist");
        let mut g = ClockGuard::load(&path);
        assert_eq!(g.observe_with("b1", 1_000_000, 100, true), (false, None));
        // A restarted daemon in the same boot still sees the step.
        let mut g = ClockGuard::load(&path);
        let (jumped, line) = g.observe_with("b1", 1_090_000, 200, true);
        assert!(jumped);
        assert!(line.is_some());
        assert_eq!(g.observe_with("b1", 1_090_010, 210, true), (true, None));
        // So does the next boot.
        let mut g = ClockGuard::load(&path);
        assert_eq!(g.observe_with("b2", 1_090_100, 10, true), (true, None));
        let (jumped, line) = g.observe_with("b2", 1_000_200, 20, true);
        assert!(!jumped);
        assert!(line.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The ledger's side, across two simulated boots.
    use charter_schedule::{Activity, UsageLedger, WeekStart};

    const DAY: i64 = 86_400;
    // 2026-12-15 10:00 UTC.
    const T0: i64 = 1_797_328_800;

    struct Machine {
        guard: ClockGuard,
        ledger: UsageLedger,
        boot: &'static str,
        boottime: i64,
    }

    impl Machine {
        /// One tick at wall `wall`, `ran` running seconds after the last,
        /// crediting `active` seconds. NTP reports synchronised throughout.
        fn tick(&mut self, wall: i64, ran: i64, active: u64) {
            self.boottime += ran;
            let (stepped, _) = self
                .guard
                .observe_with(self.boot, wall, self.boottime, true);
            self.ledger.set_clock_trusted(!stepped);
            self.ledger.set_keep_pre_roll(self.guard.step_open());
            self.ledger.credit(wall, Activity::Active, active);
        }

        fn reboot(&mut self, boot: &'static str, path: &str) {
            let snap = self.ledger.snapshot();
            self.ledger = UsageLedger::from_snapshot(&snap).unwrap();
            self.guard = ClockGuard::load(path);
            self.boot = boot;
            self.boottime = 10;
        }
    }

    fn machine(path: &str, start: i64) -> Machine {
        Machine {
            guard: ClockGuard::load(path),
            ledger: UsageLedger::new("UTC", WeekStart::Mon, start),
            boot: "b1",
            boottime: 100,
        }
    }

    #[test]
    fn a_reboot_at_a_fake_time_does_not_lose_the_days_spending() {
        let (dir, path) = temp_path("reboot");
        let mut m = machine(&path, T0);
        m.tick(T0, 0, 0);
        // Two hours spent today.
        m.tick(T0 + 60, 60, 7200);
        assert_eq!(m.ledger.used_today(T0 + 60), 7200);
        // A rogue NTP server: tomorrow. The fake midnight sets today aside.
        let fake = T0 + DAY + 120;
        m.tick(fake, 60, 600);
        assert_eq!(m.ledger.used_today(fake), 600);
        // Reboot at the fake time; the new boot sees no step of its own.
        m.reboot("b2", &path);
        m.tick(fake + 60, 0, 0);
        m.tick(fake + 120, 60, 1200);
        assert_eq!(m.ledger.used_today(fake + 120), 1800);
        // The clock comes back: everything spent today counts.
        let real = T0 + 600;
        m.tick(real, 60, 60);
        assert_eq!(m.ledger.used_today(real), 7200 + 600 + 1200 + 60);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Today's two hours, a jump to `jumps`, a reboot there, a step back to
    /// `partway` (still ahead), then the real time: nothing spent is lost.
    fn partial_return(tag: &str, jumps: &[i64], partway: i64) {
        let (dir, path) = temp_path(tag);
        let mut m = machine(&path, T0);
        m.tick(T0, 0, 0);
        m.tick(T0 + 60, 60, 7200);
        for j in jumps {
            m.tick(*j, 60, 60);
        }
        let last = *jumps.last().unwrap();
        m.reboot("b2", &path);
        m.tick(last + 60, 0, 60);
        m.tick(partway, 60, 60);
        // Across a fake midnight, and another reboot, on the way.
        m.tick(partway + 60, 60, 60);
        m.reboot("b3", &path);
        m.tick(partway + 120, 0, 60);
        let real = T0 + 3600;
        m.tick(real, 60, 60);
        let spent = 7200 + 60 * (jumps.len() as u64 + 5);
        assert_eq!(m.ledger.used_today(real), spent, "{tag}");
        // Nothing is counted twice on the next tick, and tomorrow is new.
        m.tick(real + 60, 60, 0);
        assert_eq!(m.ledger.used_today(real + 60), spent, "{tag}");
        m.tick(T0 + DAY, 60, 30);
        assert_eq!(m.ledger.used_today(T0 + DAY), 30, "{tag}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_return_after_a_reboot_does_not_lose_the_days_spending() {
        // T0 is 10:00, so 13 h 59 min 30 s later is just before a midnight.
        let before_midnight = 14 * 3600 - 30;
        partial_return("ten-nine", &[T0 + 10 * DAY], T0 + 9 * DAY);
        partial_return("midnight", &[T0 + 10 * DAY], T0 + 8 * DAY + before_midnight);
        partial_return("two", &[T0 + DAY, T0 + 10 * DAY], T0 + DAY - 3600);
    }

    #[test]
    fn a_dead_firmware_battery_corrected_by_ntp_rolls_on_time_and_locks_nobody_early() {
        let (dir, path) = temp_path("cmos");
        let mut m = machine(&path, T0 - DAY);
        // Yesterday, an hour spent; the machine is then off overnight.
        m.tick(T0 - DAY, 0, 0);
        m.tick(T0 - DAY + 60, 60, 3600);
        // This morning the firmware clock reads 2001 until NTP answers.
        m.reboot("b2", &path);
        let y2001 = 978_307_200;
        m.tick(y2001, 0, 0);
        m.tick(T0, 30, 0);
        assert!(m.guard.untrusted);
        // A new day at the right time, with nothing carried over.
        m.tick(T0 + 60, 60, 900);
        assert_eq!(m.ledger.used_today(T0 + 60), 900);
        // Tonight's midnight rolls on time while still untrusted.
        let tomorrow = T0 + 14 * 3600 + 60;
        m.tick(tomorrow, 60, 300);
        assert!(m.guard.untrusted);
        assert_eq!(m.ledger.used_today(tomorrow), 300);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

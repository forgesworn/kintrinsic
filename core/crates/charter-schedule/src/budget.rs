//! Budget (quota) evaluation. `quota_left = min over present caps of
//! (cap − used)`, saturating ≥0; absent caps unconstrained; `paused` ⇒ 0;
//! `revoked` ⇒ no constraint.

use crate::clause::GrantBudget;
use crate::minutes::MinuteSet;
use crate::usage::UsageLedger;

/// Remaining quota in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaStatus {
    Unbounded,
    Remaining(u64),
}

/// The freshest verified cross-device usage view for one child (from a
/// guardian-signed USAGE_SYNC, kind 31115) — the pooled-budget input. Built
/// from the stored payload by `charter_spine::usage_pool`; period keys are
/// compared against the ledger's CURRENT local keys, so a view from a rolled
/// day/week contributes zero (persist-last-known, never carried forward).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsolidatedUsage {
    pub day_key: String,
    pub spent_elsewhere_today_secs: u64,
    pub week_key: Option<String>,
    pub spent_elsewhere_week_secs: Option<u64>,
    /// Union-rule extension: the union of the OTHER devices' active minutes,
    /// learning included. For reporting only: enforcement never reads it.
    pub elsewhere_minutes_today: Option<MinuteSet>,
    /// The union of the OTHER devices' chargeable minutes (learning
    /// excluded): the pooled budget's union input. Absent from an older
    /// guardian, when the pool falls back to scalars.
    pub elsewhere_chargeable_minutes_today: Option<MinuteSet>,
}

/// The pooled `(today, week)` used-seconds for the quota computation.
///
/// Daily, when the view's `day_key` matches the ledger's current local day:
/// - **Union path** (both sides have CHARGEABLE minute journals):
///   `|own ∪ elsewhere| * 60` — simultaneous use across devices counts once,
///   and learning (time-free) minutes on any device count not at all. The
///   all-activity journal is not used on this path: it would charge learning.
/// - **Older guardian** (no chargeable bitmap, all-activity bitmap present):
///   `min(local + spentElsewhereTodaySecs, |own_all ∪ elsewhere_all| * 60)`.
///   The scalar charges simultaneous minutes twice and the all-activity union
///   charges learning; both over-count, so the smaller is the closer.
/// - **Scalar fallback**: `local + spentElsewhereTodaySecs`, when the view
///   has no bitmap at all. Also used when the local ledger has seconds but an
///   empty journal (a snapshot from before the journal, restored mid-day) —
///   the union would undercount the unjournaled local time.
///
/// Weekly is always scalar, gated on `week_key`. Absent/stale views only ever
/// UNDER-count the pool — a flaky relay can never cause a wrongful early lock.
///
/// The union result is FLOORED at the device's own scalar. A `MinuteSet` holds
/// 1440 slots, so on an autumn fall-back date (a 25-hour local day) the
/// repeated 01:00–01:59 ORs onto bits already set and up to an hour of real
/// time disappears from the journal while the scalar counts it correctly — see
/// `minutes.rs`. Without the floor the pooled figure could drop BELOW the
/// device's own count, handing the ward that hour back against the daily cap
/// and contradicting the under-count invariant above.
fn pooled_used(
    usage: &UsageLedger,
    consolidated: Option<&ConsolidatedUsage>,
    now_unix: i64,
) -> (u64, u64) {
    let local_today = usage.used_today(now_unix);
    let local_week = usage.used_week(now_unix);
    let Some(c) = consolidated else {
        return (local_today, local_week);
    };

    let today = if c.day_key == usage.current_day_key(now_unix) {
        let own = usage.chargeable_minutes_today(now_unix);
        let scalar = local_today.saturating_add(c.spent_elsewhere_today_secs);
        match (
            &c.elsewhere_chargeable_minutes_today,
            &c.elsewhere_minutes_today,
        ) {
            (Some(elsewhere), _) if !own.is_empty() || local_today == 0 => {
                (u64::from(own.union(elsewhere).count()) * 60).max(local_today)
            }
            // An older guardian: the all-activity union counts shared minutes
            // once but would charge learning, the scalar sum charges shared
            // minutes twice. Each only ever over-counts, so take the smaller.
            (None, Some(elsewhere)) => {
                let all = usage.minutes_today(now_unix);
                if !all.is_empty() || local_today == 0 {
                    scalar
                        .min(u64::from(all.union(elsewhere).count()) * 60)
                        .max(local_today)
                } else {
                    scalar
                }
            }
            _ => scalar,
        }
    } else {
        local_today
    };

    let week = match (&c.week_key, c.spent_elsewhere_week_secs) {
        (Some(wk), Some(elsewhere)) if *wk == usage.current_week_key(now_unix) => {
            local_week.saturating_add(elsewhere)
        }
        _ => local_week,
    };

    (today, week)
}

/// Compute the remaining quota for `budget` given `usage` at `now`.
pub fn quota_left(usage: &UsageLedger, budget: &GrantBudget, now_unix: i64) -> QuotaStatus {
    quota_left_pooled(usage, budget, None, now_unix)
}

/// [`quota_left`] with the cross-device pool: caps are drawn down by the POOLED
/// usage (`cap − pooled`), per the union rule when both minute journals exist.
/// Quota left with `extra_today_secs` added to TODAY's allowance before usage
/// is drawn down — the seam a granted extension needs.
///
/// Adding the grant *after* a saturating subtraction (the old shape) meant no
/// amount of further use could ever eat into it: `budget` sat at exactly the
/// granted figure until midnight and the ward was never re-locked, so every
/// "more time" grant was really "free for the rest of the day". Folding it
/// into the allowance makes granted minutes ordinary, spendable minutes.
///
/// Returns a SIGNED remainder so an overdrawn ward stays overdrawn: a grant
/// smaller than the deficit must not unlock them.
pub fn quota_left_signed_pooled(
    usage: &UsageLedger,
    budget: &GrantBudget,
    consolidated: Option<&ConsolidatedUsage>,
    now_unix: i64,
    // NET seconds moved on today's allowance: positive = the guardian gave
    // time, negative = the guardian took it back. Signed so the two cancel
    // exactly rather than depending on which arrived first.
    extra_today_secs: i64,
    // `baseline`: usage `(today, week)` when the day's first grant landed.
    baseline: Option<(u64, u64)>,
) -> Option<i64> {
    let (daily, weekly) = quota_parts_signed_pooled(
        usage,
        budget,
        consolidated,
        now_unix,
        extra_today_secs,
        baseline,
    );
    match (daily, weekly) {
        (None, None) => None,
        (d, w) => Some(match (d, w) {
            (Some(d), Some(w)) => d.min(w),
            (Some(d), None) => d,
            (None, Some(w)) => w,
            (None, None) => unreachable!(),
        }),
    }
}

/// The daily and weekly caps' remainders **separately**, before they are
/// collapsed to the binding one by [`quota_left_signed_pooled`].
///
/// A ward on both a daily and a weekly cap needs to be told which one is
/// running out — "40 minutes left today" and "2 hours left this week" are
/// different sentences with different consequences, and the minimum alone
/// cannot say which it is. `None` for a cap means that cap is not set (or the
/// whole budget is revoked); `(Some(0), Some(0))` means paused, whichever caps
/// the body happens to carry.
///
/// Returns SIGNED remainders for the same reason as the collapsed form: an
/// overdrawn ward must stay overdrawn.
pub fn quota_parts_signed_pooled(
    usage: &UsageLedger,
    budget: &GrantBudget,
    consolidated: Option<&ConsolidatedUsage>,
    now_unix: i64,
    extra_today_secs: i64,
    baseline: Option<(u64, u64)>,
) -> (Option<i64>, Option<i64>) {
    // A body version this build does not implement is an UNREADABLE budget,
    // not a v1 one: serde drops the fields it does not know, so a `v: 2` that
    // moved to `dailySeconds` would parse to "no caps at all". Checked BEFORE
    // `revoked`, so a future body cannot lift the cap by carrying a field that
    // happens to share a v1 name.
    if !budget.is_supported_version() {
        return (Some(0), Some(0));
    }
    if budget.revoked == Some(true) {
        return (None, None); // unbounded
    }
    if budget.paused == Some(true) {
        // Paused is zero on BOTH slots regardless of which caps are set:
        // `(None, None)` is how this function says "unbounded", so a paused
        // budget carrying no caps used to enforce nothing at all, against the
        // contract ("blocks all time (quota = 0). Distinct from absent.").
        // This is now the ONLY implementation of the rule — `quota_left_pooled`
        // delegates here rather than deciding it a second time.
        return (Some(0), Some(0));
    }
    let (pooled_today, pooled_week) = pooled_used(usage, consolidated, now_unix);
    let daily = budget.daily_minutes.map(|daily| {
        // The allowance is floored at wherever the debt stood when the grant
        // landed, so a grant to an already-overdrawn ward buys the minutes it
        // says rather than being eaten by the existing deficit. With no grant
        // (`baseline` None) this is exactly the plain allowance.
        let base = (daily as i64 * 60).max(baseline.map_or(i64::MIN, |(t, _)| t as i64));
        base + extra_today_secs - pooled_today as i64
    });
    let weekly = budget.weekly_minutes.map(|weekly| {
        // The grant lifts the week too: minutes given today are spent today,
        // and a weekly cap that ignored them would lock a ward the guardian
        // has just deliberately let on.
        let base = (weekly as i64 * 60).max(baseline.map_or(i64::MIN, |(_, w)| w as i64));
        base + extra_today_secs - pooled_week as i64
    });
    (daily, weekly)
}

/// The unsigned, saturating form of [`quota_left_signed_pooled`] with no
/// extension in play — the shape the cross-stack `budget_vectors.json` and the
/// wire-facing callers want.
///
/// It DELEGATES to [`quota_parts_signed_pooled`] rather than re-deriving the
/// rule. Two implementations of one rule in one file disagreed for months on
/// the one case nothing covered (a `paused` body with no caps: zero here,
/// unbounded in the enforcer's own function, and the enforcer's answer was the
/// one that mattered).
pub fn quota_left_pooled(
    usage: &UsageLedger,
    budget: &GrantBudget,
    consolidated: Option<&ConsolidatedUsage>,
    now_unix: i64,
) -> QuotaStatus {
    match quota_left_signed_pooled(usage, budget, consolidated, now_unix, 0, None) {
        None => QuotaStatus::Unbounded,
        Some(r) => QuotaStatus::Remaining(r.max(0) as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clause::WeekStart;
    use crate::usage::{Activity, UsageLedger};

    const TZ: &str = "Europe/London";
    const NOON: i64 = 1_782_734_400; // Mon 2026-06-29 12:00 BST

    fn budget(daily: Option<u32>, weekly: Option<u32>) -> GrantBudget {
        GrantBudget {
            model: None,
            v: 1,
            tz: TZ.into(),
            daily_minutes: daily,
            weekly_minutes: weekly,
            week_start: Some(WeekStart::Mon),
            paused: None,
            revoked: None,
            issued_at: 1,
        }
    }

    #[test]
    fn at_daily_limit_locks() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 120 * 60); // 120 min used
        assert_eq!(
            quota_left(&u, &budget(Some(120), None), NOON),
            QuotaStatus::Remaining(0)
        );
    }

    #[test]
    fn min_of_daily_and_weekly() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 60 * 60); // 60 min
                                                   // daily 120 -> 60 left; weekly 90 -> 30 left; min = 30 min = 1800s.
        assert_eq!(
            quota_left(&u, &budget(Some(120), Some(90)), NOON),
            QuotaStatus::Remaining(1800)
        );
    }

    #[test]
    fn paused_is_zero_revoked_unconstrained() {
        let u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        let mut b = budget(Some(120), None);
        b.paused = Some(true);
        assert_eq!(quota_left(&u, &b, NOON), QuotaStatus::Remaining(0));
        b.paused = None;
        b.revoked = Some(true);
        assert_eq!(quota_left(&u, &b, NOON), QuotaStatus::Unbounded);
    }

    /// The enforcer's own function (`quota_parts_signed_pooled`) and the
    /// exported one (`quota_left`) are two implementations of one rule; on a
    /// paused budget with NO caps they used to disagree — zero vs unbounded —
    /// and the enforcer's answer, the one that matters, was the wrong one.
    #[test]
    fn a_paused_budget_with_no_caps_is_still_zero_for_the_enforcer() {
        let u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        let mut b = budget(None, None);
        b.paused = Some(true);
        assert_eq!(quota_left(&u, &b, NOON), QuotaStatus::Remaining(0));
        let (daily, weekly) = quota_parts_signed_pooled(&u, &b, None, NOON, 0, None);
        assert_eq!(
            (daily, weekly),
            (Some(0), Some(0)),
            "never (None, None) = unbounded"
        );
        // A grant does not reopen a paused budget.
        let (daily, _) = quota_parts_signed_pooled(&u, &b, None, NOON, 3600, None);
        assert_eq!(daily, Some(0));
    }

    /// Paused is zero on BOTH slots whichever caps the body carries — one
    /// implementation of the rule, so the exported function and the one the
    /// enforcer calls cannot drift apart again.
    #[test]
    fn paused_is_zero_on_both_slots_whichever_caps_are_set() {
        let u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        for caps in [
            (None, None),
            (Some(120), None),
            (None, Some(600)),
            (Some(120), Some(600)),
        ] {
            let mut b = budget(caps.0, caps.1);
            b.paused = Some(true);
            assert_eq!(
                quota_parts_signed_pooled(&u, &b, None, NOON, 0, None),
                (Some(0), Some(0)),
                "paused with caps {caps:?}"
            );
            assert_eq!(
                quota_left(&u, &b, NOON),
                QuotaStatus::Remaining(0),
                "paused with caps {caps:?}"
            );
        }
    }

    /// G1: a body version this build does not implement is an UNREADABLE
    /// budget — fail-safe paused — never a v1 one whose unknown fields serde
    /// quietly dropped (a `v: 2` on `dailySeconds` would parse to "no cap").
    #[test]
    fn a_future_body_version_is_fail_safe_zero() {
        let u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        let mut b = budget(None, None);
        b.v = crate::clause::BUDGET_VERSION + 1;
        assert_eq!(
            quota_parts_signed_pooled(&u, &b, None, NOON, 0, None),
            (Some(0), Some(0))
        );
        assert_eq!(quota_left(&u, &b, NOON), QuotaStatus::Remaining(0));
        // Not even `revoked` (the one unbounded arm) survives the bump, and a
        // grant cannot buy past it either.
        b.revoked = Some(true);
        assert_eq!(quota_left(&u, &b, NOON), QuotaStatus::Remaining(0));
        assert_eq!(
            quota_parts_signed_pooled(&u, &b, None, NOON, 7200, None),
            (Some(0), Some(0))
        );
        // v1 itself is of course still honoured.
        let mut ok = budget(None, None);
        ok.v = crate::clause::BUDGET_VERSION;
        ok.revoked = Some(true);
        assert_eq!(quota_left(&u, &ok, NOON), QuotaStatus::Unbounded);
    }

    #[test]
    fn absent_caps_unconstrained() {
        let u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        assert_eq!(
            quota_left(&u, &budget(None, None), NOON),
            QuotaStatus::Unbounded
        );
    }

    // ---- pooled (B3) -------------------------------------------------------

    fn minutes(range: std::ops::Range<usize>) -> MinuteSet {
        let mut m = MinuteSet::default();
        for i in range {
            m.set(i);
        }
        m
    }

    fn view(u: &UsageLedger) -> ConsolidatedUsage {
        ConsolidatedUsage {
            day_key: u.current_day_key(NOON),
            ..ConsolidatedUsage::default()
        }
    }

    #[test]
    fn pooled_scalar_locks_when_elsewhere_plus_local_exceeds_cap() {
        // cap 60m; 30m here + 35m elsewhere = 65m pooled -> locked.
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 30 * 60);
        let c = ConsolidatedUsage {
            spent_elsewhere_today_secs: 35 * 60,
            elsewhere_minutes_today: None,
            ..view(&u)
        };
        // The local journal is non-empty but the view has no bitmap: scalar path.
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&c), NOON),
            QuotaStatus::Remaining(0)
        );
        // Without the view, only local counts.
        assert_eq!(
            quota_left(&u, &budget(Some(60), None), NOON),
            QuotaStatus::Remaining(30 * 60)
        );
    }

    #[test]
    fn pooled_union_counts_simultaneous_once() {
        // cap 60m. This device was active local minutes 720..760 (40m,
        // credited as one 40m span ending 13:40 local = minute 820... use
        // mark via credit at NOON+40m). Elsewhere covers an overlapping 30m.
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        // 40 minutes of active time ending at NOON+2400 -> local minutes 780..820.
        u.credit(NOON + 2400, Activity::Active, 2400);
        let own = u.minutes_today(NOON + 2400);
        assert_eq!(own.count(), 40);
        // Elsewhere: 30 minutes, 20 of them overlapping (local 800..830).
        let c = ConsolidatedUsage {
            day_key: u.current_day_key(NOON),
            spent_elsewhere_today_secs: 30 * 60, // scalar would say 40+30=70m -> lock
            elsewhere_chargeable_minutes_today: Some(minutes(800..830)),
            ..ConsolidatedUsage::default()
        };
        // Union = 780..830 = 50 distinct minutes -> 10m left, NOT locked.
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&c), NOON + 2400),
            QuotaStatus::Remaining(10 * 60)
        );
    }

    /// B6: the union is FLOORED at the device's own scalar. Crediting the same
    /// wall-clock minutes twice is exactly the shape of an autumn fall-back
    /// date — a 25-hour local day the 1440-slot journal cannot represent, so
    /// the second pass over 01:00–01:59 ORs onto bits already set. The scalar
    /// counts those seconds; the journal cannot. Unfloored, the pooled figure
    /// drops BELOW the local count and hands the hour back against the cap.
    #[test]
    fn pooled_union_never_falls_below_the_local_scalar() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 600); // 10 min, journals minutes 770..779
        u.credit(NOON, Activity::Active, 600); // the hour lived twice: same minutes
        assert_eq!(u.used_today(NOON), 1200);
        assert_eq!(u.minutes_today(NOON).count(), 10, "journal cannot say 20");
        let c = ConsolidatedUsage {
            elsewhere_chargeable_minutes_today: Some(MinuteSet::default()),
            ..view(&u)
        };
        // cap 30m: pooled must be the scalar 1200, not the journal's 600.
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(30), None), Some(&c), NOON),
            QuotaStatus::Remaining(600)
        );
    }

    /// Learning is time-free on every device: its minutes elsewhere and here
    /// never reach the pooled budget, overlapping or not.
    #[test]
    fn pooled_union_ignores_learning_minutes() {
        use crate::usage::Bucket;
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        // 50 minutes of learning here (local 660..710), 10 of screen at 720..730.
        u.credit_bucket(NOON - 600, Activity::Active, Bucket::Learning, 3000);
        u.credit(NOON + 600, Activity::Active, 600);
        assert_eq!(u.minutes_today(NOON + 600).count(), 60);
        assert_eq!(u.chargeable_minutes_today(NOON + 600).count(), 10);
        // Elsewhere: 10 chargeable minutes (another device's screen time);
        // its learning shows only in the all-activity bitmap.
        let c = ConsolidatedUsage {
            day_key: u.current_day_key(NOON),
            spent_elsewhere_today_secs: 10 * 60,
            elsewhere_minutes_today: Some(minutes(600..700)),
            elsewhere_chargeable_minutes_today: Some(minutes(600..610)),
            ..ConsolidatedUsage::default()
        };
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&c), NOON + 600),
            QuotaStatus::Remaining(40 * 60)
        );
        // An older guardian (no chargeable bitmap): the smaller of the scalar
        // sum (40m used) and the all-activity union (120m, learning included).
        let old = ConsolidatedUsage {
            elsewhere_chargeable_minutes_today: None,
            ..c
        };
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&old), NOON + 600),
            QuotaStatus::Remaining(40 * 60)
        );
    }

    /// An older guardian sends only the all-activity bitmap: time on two
    /// devices at once must still count once, not twice as the scalar would.
    #[test]
    fn an_older_guardian_view_counts_simultaneous_minutes_once() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON + 2400, Activity::Active, 2400); // local 780..820
        let c = ConsolidatedUsage {
            day_key: u.current_day_key(NOON),
            spent_elsewhere_today_secs: 30 * 60,
            elsewhere_minutes_today: Some(minutes(800..830)),
            elsewhere_chargeable_minutes_today: None,
            ..ConsolidatedUsage::default()
        };
        // Union 780..830 = 50m against the scalar's 70m.
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&c), NOON + 2400),
            QuotaStatus::Remaining(10 * 60)
        );
    }

    #[test]
    fn stale_day_key_falls_back_to_local_only() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 10 * 60);
        let c = ConsolidatedUsage {
            day_key: "2026-06-28".into(), // yesterday's view
            spent_elsewhere_today_secs: 55 * 60,
            elsewhere_chargeable_minutes_today: Some(minutes(0..55)),
            ..ConsolidatedUsage::default()
        };
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), Some(&c), NOON),
            QuotaStatus::Remaining(50 * 60)
        );
    }

    #[test]
    fn pooled_week_scalar_gated_on_week_key() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 60 * 60);
        let mut c = ConsolidatedUsage {
            week_key: Some(u.current_week_key(NOON)),
            spent_elsewhere_week_secs: Some(4 * 3600),
            ..view(&u)
        };
        // weekly cap 6h: 1h here + 4h elsewhere -> 1h left.
        assert_eq!(
            quota_left_pooled(&u, &budget(None, Some(360)), Some(&c), NOON),
            QuotaStatus::Remaining(3600)
        );
        // A rolled week key contributes nothing.
        c.week_key = Some("2026-06-22".into());
        assert_eq!(
            quota_left_pooled(&u, &budget(None, Some(360)), Some(&c), NOON),
            QuotaStatus::Remaining(5 * 3600)
        );
    }

    #[test]
    fn no_view_matches_old_behavior_and_never_overcounts() {
        let mut u = UsageLedger::new(TZ, WeekStart::Mon, NOON);
        u.credit(NOON, Activity::Active, 45 * 60);
        assert_eq!(
            quota_left_pooled(&u, &budget(Some(60), None), None, NOON),
            quota_left(&u, &budget(Some(60), None), NOON)
        );
    }
}

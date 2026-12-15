//! Accepted gifts waiting for the warden, keyed by gift id.
//!
//! A `gift` clause is additive, but its clause slot holds one record: two
//! gifts accepted in one poll left only the second for the warden's tick to
//! find, and the first ten minutes never reached the extension ledger. So the
//! broker also files every accepted gift here, under its id, before it
//! raises the slot's floor; the warden applies every live gift it finds (the
//! extension ledger is idempotent by id) and retires each one once that
//! ledger is on disk. A restart between acceptance and application loses
//! nothing.
//!
//! The record lives in the ward's clause store at
//! [`PENDING_GIFTS_STORE_KEY`]. A release retires every gift in it and keeps
//! the record (see [`seal_for_release`]), so a release and re-pair cannot
//! apply a gift twice. Its store `issued_at` is a write counter.
//!
//! An id is remembered until its gift expires, and a gift is accepted only
//! within [`GIFT_ID_RETENTION_SECS`] of its `issuedAt` and lasting no longer
//! than that, so the record stays small and a retired id outlives every
//! copy of its gift that could still be accepted. A record that cannot be
//! read is started again, refusing every gift issued before that moment:
//! the ids it held are gone. The new record is saved at once, with the
//! damaged one copied aside, so that moment stays put.

use std::collections::BTreeMap;
use std::sync::Mutex;

use charter_proto::{ClauseKind, GiftBody, PENDING_GIFTS_STORE_KEY};
use charter_sys::error::SysResult;
use charter_sys::persistence::ChildClauseStore;
use serde::{Deserialize, Serialize};

/// How long after its `issuedAt` a gift may be accepted, and the longest a
/// gift may last: two days. The guardian's app sends a gift lasting to the
/// end of the ward's day, never more than 25 hours.
pub const GIFT_ID_RETENTION_SECS: u64 = 2 * 24 * 60 * 60;

/// Is `gift` within [`GIFT_ID_RETENTION_SECS`]: issued no longer ago than
/// that, and expiring no later than that after issue?
pub fn within_retention(gift: &GiftBody, now: u64) -> bool {
    now.saturating_sub(gift.issued_at) <= GIFT_ID_RETENTION_SECS
        && gift.expires_at.saturating_sub(gift.issued_at) <= GIFT_ID_RETENTION_SECS
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PendingGifts {
    /// Bumped on every write: the store refuses a record at or below its
    /// floor, and retiring a gift must still be a newer write.
    seq: u64,
    gifts: BTreeMap<String, GiftBody>,
    /// Applied gifts, id -> `expiresAt`, so the one still in the clause slot
    /// is not offered again. Pruned once expired.
    #[serde(default)]
    retired: BTreeMap<String, u64>,
    /// When a damaged record was started again: a gift issued before this
    /// may have been applied already, so it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered_at: Option<u64>,
}

impl PendingGifts {
    fn admits(&self, gift: &GiftBody) -> bool {
        self.recovered_at.is_none_or(|at| gift.issued_at >= at)
    }
}

/// Per ward, when a damaged record was first started again this run, while
/// the new one could not be saved: every later load refuses from that
/// moment, not from its own.
static UNSAVED_RECOVERY: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// The record, or, when it is there but cannot be read, a fresh one that
/// refuses every gift issued before `now` (see [`recover`]). An unreadable
/// store is an error.
fn load(store: &impl ChildClauseStore, subject_hex: &str, now: u64) -> SysResult<PendingGifts> {
    let floor = store.highest_issued_at(subject_hex, PENDING_GIFTS_STORE_KEY)?;
    let mut rec = match store.get_child_clause(subject_hex, PENDING_GIFTS_STORE_KEY) {
        Ok(Some(json)) => match serde_json::from_str::<PendingGifts>(&json) {
            Ok(rec) => rec,
            Err(_) => return Ok(recover(store, subject_hex, floor, now)),
        },
        Ok(None) => PendingGifts::default(),
        // The floor read, the record did not: the record itself is torn.
        Err(_) if floor.is_some() => return Ok(recover(store, subject_hex, floor, now)),
        Err(e) => return Err(e),
    };
    rec.seq = rec.seq.max(floor.unwrap_or(0));
    Ok(rec)
}

/// Start a damaged record again above its floor, refusing every gift issued
/// before now, and save it at once, the damaged one copied aside: built
/// afresh on every load, its cut-off would move on and refuse every later
/// gift. If it cannot be saved, the first cut-off holds for this run.
fn recover(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    floor: Option<u64>,
    now: u64,
) -> PendingGifts {
    let mut unsaved = UNSAVED_RECOVERY.lock().unwrap_or_else(|e| e.into_inner());
    let first = !unsaved.contains_key(subject_hex);
    let at = *unsaved.entry(subject_hex.to_string()).or_insert(now);
    let mut rec = PendingGifts {
        seq: floor.unwrap_or(0),
        recovered_at: Some(at),
        ..PendingGifts::default()
    };
    if let Err(e) = store.set_aside(subject_hex, PENDING_GIFTS_STORE_KEY) {
        if first {
            eprintln!("charter: could not keep a copy of a damaged gift record ({e:?})");
        }
    }
    match save(store, subject_hex, &mut rec) {
        Ok(()) => {
            unsaved.remove(subject_hex);
            eprintln!(
                "charter: a ward's gift record was damaged and is started again; gifts issued \
                 before {at} are refused"
            );
        }
        // Once per run, not on every load.
        Err(e) if first => eprintln!(
            "charter: a ward's gift record was damaged and could not be started again ({e:?}); \
             gifts issued before {at} are refused"
        ),
        Err(_) => {}
    }
    rec
}

fn save(store: &impl ChildClauseStore, subject_hex: &str, rec: &mut PendingGifts) -> SysResult<()> {
    rec.seq += 1;
    let json = serde_json::to_string(&*rec).expect("pending gifts serialise");
    store.put_child_clause(subject_hex, PENDING_GIFTS_STORE_KEY, rec.seq, &json)?;
    Ok(())
}

/// May `body`, a gift, be accepted for this ward now? No when it is not a
/// live gift, falls outside [`GIFT_ID_RETENTION_SECS`], was issued before
/// a damaged record was started again, or is retired and no longer the
/// slot's (a release keeps retired ids and clears the slot: a replay must
/// not put it back where a warden reading only the slot would apply it). A
/// gift already filed passes, as does the slot's own: [`record_pending_gift`]
/// leaves it as it is.
pub fn gift_admissible(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    body: &serde_json::Value,
    now: u64,
) -> SysResult<bool> {
    let Ok(gift) = serde_json::from_value::<GiftBody>(body.clone()) else {
        return Ok(false);
    };
    if gift.minutes_now(now).is_none() || !within_retention(&gift, now) {
        return Ok(false);
    }
    let rec = load(store, subject_hex, now)?;
    if rec.retired.contains_key(&gift.id) {
        let slot = store.get_child_clause(subject_hex, ClauseKind::Gift.store_key())?;
        let in_slot = slot
            .and_then(|json| serde_json::from_str::<GiftBody>(&json).ok())
            .is_some_and(|g| g.id == gift.id);
        if !in_slot {
            return Ok(false);
        }
    }
    Ok(rec.admits(&gift))
}

/// File an accepted gift clause body under its id. `Ok(true)` when it was
/// newly filed; a gift already filed or retired is left as it is
/// (`Ok(false)`), as is a body that is not a gift, one outside
/// [`GIFT_ID_RETENTION_SECS`] or one issued before a damaged record was
/// started again. Expired gifts are pruned on the way: a retired id is kept
/// until its gift expires, so the caller must refuse an expired gift for a
/// replay never to land.
pub fn record_pending_gift(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    body: &serde_json::Value,
    now: u64,
) -> SysResult<bool> {
    let Ok(gift) = serde_json::from_value::<GiftBody>(body.clone()) else {
        return Ok(false);
    };
    let mut rec = load(store, subject_hex, now)?;
    if rec.gifts.contains_key(&gift.id) || rec.retired.contains_key(&gift.id) {
        return Ok(false);
    }
    if !rec.admits(&gift) || !within_retention(&gift, now) {
        return Ok(false);
    }
    rec.gifts.retain(|_, g| g.expires_at > now);
    rec.retired.retain(|_, exp| *exp > now);
    rec.gifts.insert(gift.id.clone(), gift);
    save(store, subject_hex, &mut rec).map(|()| true)
}

/// Every gift for this ward that should be applied now, oldest first: the
/// pending record's live gifts plus the one in the clause slot (a gift
/// accepted before the record existed). The warden applies each through its
/// extension ledger, keyed `gift:<id>`, then calls [`retire_gift`] once that
/// ledger is saved.
pub fn live_gifts(store: &impl ChildClauseStore, subject_hex: &str, now: u64) -> Vec<GiftBody> {
    let Ok(rec) = load(store, subject_hex, now) else {
        return Vec::new();
    };
    let mut by_id = rec.gifts.clone();
    if let Ok(Some(json)) = store.get_child_clause(subject_hex, ClauseKind::Gift.store_key()) {
        if let Ok(g) = serde_json::from_str::<GiftBody>(&json) {
            if !rec.retired.contains_key(&g.id) {
                by_id.entry(g.id.clone()).or_insert(g);
            }
        }
    }
    let mut out: Vec<GiftBody> = by_id
        .into_values()
        .filter(|g| g.minutes_now(now).is_some() && within_retention(g, now) && rec.admits(g))
        .collect();
    out.sort_by(|a, b| a.issued_at.cmp(&b.issued_at).then(a.id.cmp(&b.id)));
    out
}

/// Retire an applied gift (and any that have expired). Call only once the
/// extension ledger holding it is durable.
pub fn retire_gift(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    id: &str,
    now: u64,
) -> SysResult<()> {
    let mut rec = load(store, subject_hex, now)?;
    if rec.retired.contains_key(id) {
        return Ok(());
    }
    // The slot's gift may never have been filed (accepted before this
    // record existed): retire it by its own expiry.
    let expires_at = match rec.gifts.remove(id) {
        Some(g) => g.expires_at,
        None => match store.get_child_clause(subject_hex, ClauseKind::Gift.store_key()) {
            Ok(Some(json)) => match serde_json::from_str::<GiftBody>(&json) {
                Ok(g) if g.id == id => g.expires_at,
                _ => return Ok(()),
            },
            _ => return Ok(()),
        },
    };
    rec.gifts.retain(|_, g| g.expires_at > now);
    rec.retired.retain(|_, exp| *exp > now);
    rec.retired.insert(id.to_string(), expires_at);
    save(store, subject_hex, &mut rec)
}

/// Before a release clears the clause store: retire every gift each ward
/// has, applied or not, each until it expires, so that the record the
/// release keeps (see [`release_clear`]) offers nothing and a re-paired
/// device refuses every copy of them.
pub fn seal_for_release(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    now: u64,
) -> SysResult<()> {
    let mut rec = load(store, subject_hex, now)?;
    let pending = std::mem::take(&mut rec.gifts);
    let mut retired: Vec<(String, u64)> = pending
        .into_iter()
        .map(|(id, g)| (id, g.expires_at))
        .collect();
    if let Ok(Some(json)) = store.get_child_clause(subject_hex, ClauseKind::Gift.store_key()) {
        if let Ok(g) = serde_json::from_str::<GiftBody>(&json) {
            retired.push((g.id, g.expires_at));
        }
    }
    rec.retired.retain(|_, exp| *exp > now);
    for (id, exp) in retired {
        if exp > now {
            rec.retired.entry(id).or_insert(exp);
        }
    }
    save(store, subject_hex, &mut rec)
}

/// The release's clear of the per-ward clause store: every ward's gifts
/// sealed (see [`seal_for_release`]), then every clause cleared but the
/// gift record. A ward whose gifts cannot be sealed loses its record too,
/// and if that fails, or the wards cannot be listed, everything is cleared:
/// no gift of the released pairing is ever offered.
pub fn release_clear(store: &impl ChildClauseStore, now: u64) -> SysResult<()> {
    let Ok(subjects) = store.subjects() else {
        return store.clear_all();
    };
    let mut unsealed = false;
    for subject in subjects {
        if seal_for_release(store, &subject, now).is_err() {
            unsealed |= store.clear_for(&subject).is_err();
        }
    }
    if unsealed {
        store.clear_all()
    } else {
        store.clear_all_but(PENDING_GIFTS_STORE_KEY)
    }
}

#[cfg(all(test, feature = "mock"))]
mod tests {
    use super::*;
    use charter_sys::persistence::{MockChildClauseStore, MockDisk};
    use serde_json::json;

    const S: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const NOW: u64 = 1_700_000_000;

    fn gift(id: &str, issued_at: u64, minutes: u16) -> serde_json::Value {
        json!({"v": 1, "issuedAt": issued_at, "id": id, "minutes": minutes, "expiresAt": NOW + 3600})
    }

    #[test]
    fn two_gifts_are_both_live_until_retired() {
        let store = MockChildClauseStore::new(MockDisk::new());
        record_pending_gift(&store, S, &gift("a", NOW - 20, 10), NOW).unwrap();
        record_pending_gift(&store, S, &gift("b", NOW - 10, 20), NOW).unwrap();
        record_pending_gift(&store, S, &gift("a", NOW - 20, 10), NOW).unwrap();
        let ids: Vec<_> = live_gifts(&store, S, NOW)
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
        retire_gift(&store, S, "a", NOW).unwrap();
        let ids: Vec<_> = live_gifts(&store, S, NOW)
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, ["b"]);
        retire_gift(&store, S, "b", NOW).unwrap();
        assert!(live_gifts(&store, S, NOW).is_empty());
    }

    #[test]
    fn a_retired_slot_gift_is_not_offered_again() {
        let store = MockChildClauseStore::new(MockDisk::new());
        let body = gift("a", NOW - 20, 10).to_string();
        store
            .put_child_clause(S, ClauseKind::Gift.store_key(), NOW - 20, &body)
            .unwrap();
        assert_eq!(live_gifts(&store, S, NOW).len(), 1);
        retire_gift(&store, S, "a", NOW).unwrap();
        assert!(live_gifts(&store, S, NOW).is_empty());
        // Nor filed again by a redelivery.
        record_pending_gift(&store, S, &gift("a", NOW - 20, 10), NOW).unwrap();
        assert!(live_gifts(&store, S, NOW).is_empty());
    }

    /// A damaged record is started again once, saved, with the damage kept
    /// aside: a gift issued after that, and accepted later, still lands.
    #[test]
    fn a_damaged_record_is_started_again_once() {
        const W: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let disk = MockDisk::new();
        let store = MockChildClauseStore::new(disk.clone());
        store
            .put_child_clause(W, PENDING_GIFTS_STORE_KEY, 1_000, "{\"seq\":")
            .unwrap();
        assert!(live_gifts(&store, W, NOW).is_empty());
        assert_eq!(
            disk.set_aside_record(W, PENDING_GIFTS_STORE_KEY).as_deref(),
            Some("{\"seq\":")
        );
        let later = gift("later", NOW + 30, 10);
        assert!(gift_admissible(&store, W, &later, NOW + 60).unwrap());
        assert!(record_pending_gift(&store, W, &later, NOW + 60).unwrap());
        assert!(!gift_admissible(&store, W, &gift("before", NOW - 1, 10), NOW + 60).unwrap());
    }

    /// When the started-again record cannot be saved, its first cut-off
    /// holds for the rest of the run.
    #[test]
    fn an_unsaved_recovery_keeps_its_first_cut_off() {
        const W: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let disk = MockDisk::new();
        let store = MockChildClauseStore::new(disk.clone());
        store
            .put_child_clause(W, PENDING_GIFTS_STORE_KEY, 1_000, "{\"seq\":")
            .unwrap();
        disk.break_clause_writes();
        assert!(live_gifts(&store, W, NOW).is_empty());
        let later = gift("later", NOW + 30, 10);
        assert!(gift_admissible(&store, W, &later, NOW + 60).unwrap());
        assert!(!gift_admissible(&store, W, &gift("before", NOW - 1, 10), NOW + 60).unwrap());
        // Saved at last: from then on the record holds it.
        disk.repair_clause_writes();
        assert!(gift_admissible(&store, W, &later, NOW + 90).unwrap());
        assert!(gift_admissible(&store, W, &later, NOW + 120).unwrap());
    }

    #[test]
    fn expired_gifts_are_not_live() {
        let store = MockChildClauseStore::new(MockDisk::new());
        record_pending_gift(&store, S, &gift("a", NOW - 20, 10), NOW).unwrap();
        assert!(live_gifts(&store, S, NOW + 3600).is_empty());
    }
}

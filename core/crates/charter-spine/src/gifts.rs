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
//! [`PENDING_GIFTS_STORE_KEY`], so a release clears it with the clauses. Its
//! store `issued_at` is a write counter.

use std::collections::BTreeMap;

use charter_proto::{ClauseKind, GiftBody, PENDING_GIFTS_STORE_KEY};
use charter_sys::error::SysResult;
use charter_sys::persistence::ChildClauseStore;
use serde::{Deserialize, Serialize};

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
}

fn load(store: &impl ChildClauseStore, subject_hex: &str) -> SysResult<PendingGifts> {
    let floor = store.highest_issued_at(subject_hex, PENDING_GIFTS_STORE_KEY)?;
    let mut rec = match store.get_child_clause(subject_hex, PENDING_GIFTS_STORE_KEY)? {
        Some(json) => serde_json::from_str::<PendingGifts>(&json).unwrap_or_default(),
        None => PendingGifts::default(),
    };
    // A torn or unparseable record starts again above its floor.
    rec.seq = rec.seq.max(floor.unwrap_or(0));
    Ok(rec)
}

fn save(store: &impl ChildClauseStore, subject_hex: &str, mut rec: PendingGifts) -> SysResult<()> {
    rec.seq += 1;
    let json = serde_json::to_string(&rec).expect("pending gifts serialise");
    store.put_child_clause(subject_hex, PENDING_GIFTS_STORE_KEY, rec.seq, &json)?;
    Ok(())
}

/// File an accepted gift clause body under its id. `Ok(true)` when it was
/// newly filed; a gift already filed or retired is left as it is
/// (`Ok(false)`), as is a body that is not a gift. Expired gifts are pruned
/// on the way: a retired id is kept until its gift expires, so the caller
/// must refuse an expired gift for a replay never to land.
pub fn record_pending_gift(
    store: &impl ChildClauseStore,
    subject_hex: &str,
    body: &serde_json::Value,
    now: u64,
) -> SysResult<bool> {
    let Ok(gift) = serde_json::from_value::<GiftBody>(body.clone()) else {
        return Ok(false);
    };
    let mut rec = load(store, subject_hex)?;
    if rec.gifts.contains_key(&gift.id) || rec.retired.contains_key(&gift.id) {
        return Ok(false);
    }
    rec.gifts.retain(|_, g| g.expires_at > now);
    rec.retired.retain(|_, exp| *exp > now);
    rec.gifts.insert(gift.id.clone(), gift);
    save(store, subject_hex, rec).map(|()| true)
}

/// Every gift for this ward that should be applied now, oldest first: the
/// pending record's live gifts plus the one in the clause slot (a gift
/// accepted before the record existed). The warden applies each through its
/// extension ledger, keyed `gift:<id>`, then calls [`retire_gift`] once that
/// ledger is saved.
pub fn live_gifts(store: &impl ChildClauseStore, subject_hex: &str, now: u64) -> Vec<GiftBody> {
    let rec = load(store, subject_hex).unwrap_or_default();
    let mut by_id = rec.gifts;
    if let Ok(Some(json)) = store.get_child_clause(subject_hex, ClauseKind::Gift.store_key()) {
        if let Ok(g) = serde_json::from_str::<GiftBody>(&json) {
            if !rec.retired.contains_key(&g.id) {
                by_id.entry(g.id.clone()).or_insert(g);
            }
        }
    }
    let mut out: Vec<GiftBody> = by_id
        .into_values()
        .filter(|g| g.minutes_now(now).is_some())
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
    let mut rec = load(store, subject_hex)?;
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
    save(store, subject_hex, rec)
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

    #[test]
    fn expired_gifts_are_not_live() {
        let store = MockChildClauseStore::new(MockDisk::new());
        record_pending_gift(&store, S, &gift("a", NOW - 20, 10), NOW).unwrap();
        assert!(live_gifts(&store, S, NOW + 3600).is_empty());
    }
}

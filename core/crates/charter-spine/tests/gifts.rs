//! Gifts are additive, so every accepted gift must reach the warden, even
//! when a second one replaces the first in the clause slot before a tick.

#![cfg(feature = "mock")]

use charter_primitives::{kinds, PubKey};
use charter_proto::{ClauseKind, PENDING_GIFTS_STORE_KEY};
use charter_spine::gifts::{live_gifts, retire_gift};
use charter_spine::ports::NullEventSink;
use charter_spine::{Broker, EnactorRegistry, MockTransport};
use charter_sys::persistence::ChildClauseStore;
use charter_sys::{MockSystem, SystemLayer};
use charter_transport::ScriptedEntropy;
use charter_verify::test_support::{sign_event, ClauseBuilder, TestGuardian};

const NOW: u64 = 1_700_001_000;
const WARD: PubKey = PubKey::from_bytes([0xBB; 32]);

#[tokio::test]
async fn two_gifts_in_one_poll_both_reach_the_warden() {
    let guardian = TestGuardian::new();
    let b = Broker::new(
        MockSystem::new(NOW),
        MockTransport::new(guardian.pubkey(), PubKey::from_bytes([0x42; 32])),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        WARD,
    );
    let first = ClauseBuilder::gift(NOW - 20, "g1", 10, NOW + 3600).build(&guardian);
    let second = ClauseBuilder::gift(NOW - 10, "g2", 20, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(first, guardian.pubkey());
    b.transport().deliver_clause(second, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 2);

    let subject = WARD.to_hex();
    let live: Vec<(String, u16)> = live_gifts(b.sys().child_clauses(), &subject, NOW)
        .into_iter()
        .map(|g| (g.id, g.minutes))
        .collect();
    assert_eq!(live, [("g1".to_string(), 10), ("g2".to_string(), 20)]);

    // Applied and retired: neither is offered again, though g2 is still in
    // the slot.
    retire_gift(b.sys().child_clauses(), &subject, "g1", NOW).unwrap();
    retire_gift(b.sys().child_clauses(), &subject, "g2", NOW).unwrap();
    assert!(live_gifts(b.sys().child_clauses(), &subject, NOW).is_empty());
}

fn broker(guardian: &TestGuardian) -> Broker<MockSystem, MockTransport, ScriptedEntropy> {
    Broker::new(
        MockSystem::new(NOW),
        MockTransport::new(guardian.pubkey(), PubKey::from_bytes([0x42; 32])),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        WARD,
    )
}

fn live_ids(b: &Broker<MockSystem, MockTransport, ScriptedEntropy>) -> Vec<String> {
    live_gifts(b.sys().child_clauses(), &WARD.to_hex(), NOW)
        .into_iter()
        .map(|g| g.id)
        .collect()
}

/// Relays serve newest first: the newer gift must not shut out the older.
#[tokio::test]
async fn gifts_served_newest_first_both_land() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let older = ClauseBuilder::gift(NOW - 20, "g1", 10, NOW + 3600).build(&guardian);
    let newer = ClauseBuilder::gift(NOW - 10, "g2", 20, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(newer, guardian.pubkey());
    b.transport().deliver_clause(older, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 2);
    assert_eq!(live_ids(&b), ["g1", "g2"]);
}

#[tokio::test]
async fn an_older_gift_in_a_later_poll_still_lands() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let newer = ClauseBuilder::gift(NOW - 10, "g2", 20, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(newer, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    let older = ClauseBuilder::gift(NOW - 20, "g1", 10, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(older, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    assert_eq!(live_ids(&b), ["g1", "g2"]);
}

/// An expired gift is refused outright, and a retired one is never offered
/// again however often it is replayed.
#[tokio::test]
async fn an_expired_or_retired_gift_does_not_land_again() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let dead = ClauseBuilder::gift(NOW - 20, "old", 10, NOW - 1).build(&guardian);
    b.transport().deliver_clause(dead, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 0);

    let g = ClauseBuilder::gift(NOW - 10, "g1", 10, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(g.clone(), guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    retire_gift(b.sys().child_clauses(), &WARD.to_hex(), "g1", NOW).unwrap();
    b.transport().deliver_clause(g, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 0);
    assert!(live_ids(&b).is_empty());
}

/// Each poll files clauses oldest first, so a newer schedule served ahead
/// of an older one is the one left standing, and both are counted.
#[tokio::test]
async fn a_poll_files_clauses_in_the_order_issued() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let older = ClauseBuilder::schedule(NOW - 20).build(&guardian);
    let newer = ClauseBuilder::schedule(NOW - 10).build(&guardian);
    b.transport().deliver_clause(newer, guardian.pubkey());
    b.transport().deliver_clause(older, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 2);
}

const MACHINE: PubKey = PubKey::from_bytes([0x42; 32]);

fn broker_over(
    guardian: &TestGuardian,
    disk: charter_sys::persistence::MockDisk,
) -> Broker<MockSystem, MockTransport, ScriptedEntropy> {
    Broker::new(
        MockSystem::over_disk(NOW, disk),
        MockTransport::new(guardian.pubkey(), MACHINE),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        WARD,
    )
}

/// A gift outside the id retention is refused: issued too long ago, or
/// lasting longer than the retention after issue.
#[tokio::test]
async fn a_gift_outside_the_id_retention_is_refused() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let r = charter_spine::gifts::GIFT_ID_RETENTION_SECS;
    let stale = ClauseBuilder::gift(NOW - r - 1, "stale", 10, NOW + 3600).build(&guardian);
    let long = ClauseBuilder::gift(NOW - 10, "long", 10, NOW - 10 + r + 1).build(&guardian);
    b.transport().deliver_clause(stale, guardian.pubkey());
    b.transport().deliver_clause(long, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 0);
    assert!(live_ids(&b).is_empty());
    // What the guardian's app sends, to the end of the ward's day, lands.
    let honest = ClauseBuilder::gift(NOW - 10, "eod", 10, NOW - 10 + 25 * 3600).build(&guardian);
    b.transport().deliver_clause(honest, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    assert_eq!(live_ids(&b), ["eod"]);
}

/// A release, then a re-pair over the same disk: neither the applied gift
/// nor the one still pending can land again.
#[tokio::test]
async fn a_gift_cannot_land_twice_across_a_release_and_re_pair() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let disk = b.sys().disk();
    let g1 = ClauseBuilder::gift(NOW - 20, "g1", 10, NOW + 3600).build(&guardian);
    let g2 = ClauseBuilder::gift(NOW - 10, "g2", 20, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(g1.clone(), guardian.pubkey());
    b.transport().deliver_clause(g2.clone(), guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 2);
    retire_gift(b.sys().child_clauses(), &WARD.to_hex(), "g1", NOW).unwrap();

    let release = sign_event(
        &guardian.signer,
        kinds::CHARTER_DEVICE_RELEASE,
        NOW,
        vec![kinds::marker_tag()],
        serde_json::json!({"v": 1, "machine": MACHINE.to_hex(), "issuedAt": NOW}).to_string(),
    );
    b.transport().deliver_release(release, guardian.pubkey());
    assert!(b.poll_once().await.released);
    // Nothing the released guardian set is offered.
    assert!(live_ids(&b).is_empty());
    assert!(b
        .sys()
        .child_clauses()
        .get_child_clause(&WARD.to_hex(), ClauseKind::Gift.store_key())
        .unwrap()
        .is_none());

    let again = broker_over(&guardian, disk);
    again.transport().deliver_clause(g1, guardian.pubkey());
    again.transport().deliver_clause(g2, guardian.pubkey());
    assert_eq!(again.poll_once().await.clauses_accepted, 0);
    assert!(live_ids(&again).is_empty());
    let g3 = ClauseBuilder::gift(NOW - 5, "g3", 5, NOW + 3600).build(&guardian);
    again.transport().deliver_clause(g3, guardian.pubkey());
    assert_eq!(again.poll_once().await.clauses_accepted, 1);
    assert_eq!(live_ids(&again), ["g3"]);
}

/// A gift record that cannot be read is started again, and every gift
/// issued before then is refused: its id may be one the lost record held.
#[tokio::test]
async fn after_a_damaged_gift_record_older_gifts_are_refused() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let g1 = ClauseBuilder::gift(NOW - 20, "g1", 10, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(g1.clone(), guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    retire_gift(b.sys().child_clauses(), &WARD.to_hex(), "g1", NOW).unwrap();
    // Torn: the record is there but no longer parses.
    b.sys()
        .child_clauses()
        .put_child_clause(&WARD.to_hex(), PENDING_GIFTS_STORE_KEY, 1_000, "{\"seq\":")
        .unwrap();
    b.transport().deliver_clause(g1, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 0);
    assert!(live_ids(&b).is_empty(), "nor offered from the slot");
    let later = ClauseBuilder::gift(NOW, "g2", 10, NOW + 3600).build(&guardian);
    b.transport().deliver_clause(later, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    assert_eq!(live_ids(&b), ["g2"]);
}

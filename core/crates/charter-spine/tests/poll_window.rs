//! How far back the broker asks the relays, and which old clauses it still
//! takes. A clause sent while the device was away must still be collected
//! (30 days back after start or an outage), while a clause from an earlier
//! pairing must never configure this one.

#![cfg(feature = "mock")]

use charter_primitives::PubKey;
use charter_proto::ClauseKind;
use charter_spine::ports::NullEventSink;
use charter_spine::{Broker, EnactorRegistry, MockTransport};
use charter_sys::clock::Clock;
use charter_sys::persistence::{ChildClauseStore, PairingStore};
use charter_sys::{MockSystem, SystemLayer};
use charter_transport::nip59::{CLAUSE_WRAP_MAX_AGE_SECS, MAX_JITTER_SECS, POLL_RESYNC_GAP_SECS};
use charter_transport::ScriptedEntropy;
use charter_verify::test_support::{ClauseBuilder, TestGuardian};
use serde_json::json;

const NOW: u64 = 1_700_001_000;
const DAY: u64 = 24 * 60 * 60;
const ALICE: PubKey = PubKey::from_bytes([0xA1; 32]);

fn broker(guardian: &TestGuardian) -> Broker<MockSystem, MockTransport, ScriptedEntropy> {
    Broker::new(
        MockSystem::new(NOW),
        MockTransport::new(guardian.pubkey(), PubKey::from_bytes([0x42; 32])),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        PubKey::from_bytes([0xBB; 32]),
    )
}

fn pair_at(b: &Broker<MockSystem, MockTransport, ScriptedEntropy>, paired_at: u64) {
    b.sys()
        .pairing()
        .save(&json!({ "paired_at": paired_at }).to_string())
        .unwrap();
}

#[tokio::test]
async fn first_poll_looks_back_thirty_days_then_two() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    assert_eq!(b.cursor(), NOW - CLAUSE_WRAP_MAX_AGE_SECS);
    b.poll_once().await;
    assert_eq!(b.cursor(), NOW - MAX_JITTER_SECS);
}

#[tokio::test]
async fn an_outage_over_an_hour_brings_back_the_long_lookback() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.poll_once().await;

    // Relays unreachable: the round does not count as a success.
    b.sys().mock_clock().advance_secs(30 * 60);
    b.transport().set_relays_unreachable(true);
    b.poll_once().await;
    assert_eq!(b.cursor(), b.sys().clock().now_utc() - MAX_JITTER_SECS);

    b.sys().mock_clock().advance_secs(POLL_RESYNC_GAP_SECS);
    b.transport().set_relays_unreachable(true);
    b.poll_once().await;
    let now = b.sys().clock().now_utc();
    assert_eq!(b.cursor(), now - CLAUSE_WRAP_MAX_AGE_SECS);

    // A round that reaches a relay returns it to the short window.
    b.poll_once().await;
    assert_eq!(b.cursor(), now - MAX_JITTER_SECS);
}

#[tokio::test]
async fn a_clause_from_an_earlier_pairing_is_refused() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    pair_at(&b, NOW - DAY);

    let old = ClauseBuilder::schedule(NOW - 4 * DAY)
        .subject(ALICE)
        .build(&guardian);
    b.transport().deliver_clause(old, guardian.pubkey());
    assert_eq!(b.pairing_floor_refusals(), 0);
    let counts = b.poll_once().await;
    assert_eq!(counts.clauses_accepted, 0);
    assert_eq!(b.pairing_floor_refusals(), 1, "counted for STATUS");
    assert_eq!(
        b.sys()
            .child_clauses()
            .get_child_clause(&ALICE.to_hex(), ClauseKind::Schedule.store_key())
            .unwrap(),
        None
    );

    // Within two days of the pairing it is this pairing's clause.
    let recent = ClauseBuilder::schedule(NOW - 2 * DAY)
        .subject(ALICE)
        .build(&guardian);
    b.transport().deliver_clause(recent, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
}

/// Paired while the clock ran five days fast, then put right: the clauses
/// sent since must still land.
#[tokio::test]
async fn a_pairing_stamped_by_a_fast_clock_still_takes_new_clauses() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    pair_at(&b, NOW + 5 * DAY);
    let fresh = ClauseBuilder::schedule(NOW - 60)
        .subject(ALICE)
        .build(&guardian);
    b.transport().deliver_clause(fresh, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);
    assert_eq!(b.pairing_floor_refusals(), 0);
}

#[tokio::test]
async fn a_poll_purges_expired_consumed_ids() {
    use charter_primitives::ReqId;
    use charter_sys::persistence::ConsumedIdStore;
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let old = ReqId::from_bytes([1; 32]);
    let live = ReqId::from_bytes([2; 32]);
    assert!(b
        .sys()
        .consumed_ids()
        .check_and_consume(&old, NOW - 1)
        .unwrap());
    assert!(b
        .sys()
        .consumed_ids()
        .check_and_consume(&live, NOW + 60)
        .unwrap());
    b.poll_once().await;
    assert!(
        b.sys()
            .consumed_ids()
            .check_and_consume(&old, NOW + 1)
            .unwrap(),
        "expired, so forgotten"
    );
    assert!(!b
        .sys()
        .consumed_ids()
        .check_and_consume(&live, NOW + 60)
        .unwrap());
}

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

/// What a relay still owes lives in memory: the stamp kept for a restart
/// is no later than its oldest second, so the restart looks back for it.
#[tokio::test]
async fn the_kept_stamp_is_no_later_than_what_a_relay_still_owes() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    assert_eq!(b.poll_stamp(), None, "nothing read yet");
    b.poll_once().await;
    assert_eq!(b.poll_stamp(), Some(NOW));
    b.transport().set_owed_floor(Some(NOW + 60));
    assert_eq!(b.poll_stamp(), Some(NOW), "owed only after the last poll");
    b.transport().set_owed_floor(Some(NOW - 3 * DAY));
    assert_eq!(b.poll_stamp(), Some(NOW - 3 * DAY));

    // A restart a minute later takes the long lookback.
    let again = broker(&guardian);
    again.sys().mock_clock().set_utc(NOW + 60);
    again.restore_last_ok_poll(b.poll_stamp().unwrap());
    assert_eq!(again.cursor(), NOW + 60 - CLAUSE_WRAP_MAX_AGE_SECS);
}

/// A poll stamped while the clock ran fast is not kept once the clock is
/// put right, and the next complete poll is kept although it is earlier.
#[tokio::test]
async fn a_stamp_made_by_a_fast_clock_is_not_kept_after_the_fix() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.sys().mock_clock().set_utc(NOW + 5 * DAY);
    b.poll_once().await;
    assert_eq!(b.poll_stamp(), Some(NOW + 5 * DAY));
    b.sys().mock_clock().set_utc(NOW);
    assert_eq!(b.poll_stamp(), None, "ahead of the clock: says nothing");
    b.transport().set_relays_unreachable(true);
    b.poll_once().await;
    assert_eq!(b.poll_stamp(), None);
    b.poll_once().await;
    assert_eq!(b.poll_stamp(), Some(NOW));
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

/// A relay that reads the window but says whether it got to the end.
#[derive(Clone)]
struct ShortRelay {
    inner: charter_sys::relay::MockRelayTransport,
    complete: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reads: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl charter_sys::relay::RelayTransport for ShortRelay {
    async fn publish(
        &self,
        relays: &[charter_sys::relay::RelayUrl],
        ev: charter_primitives::NostrEvent,
    ) -> Vec<(
        charter_sys::relay::RelayUrl,
        charter_sys::relay::PublishOutcome,
    )> {
        self.inner.publish(relays, ev).await
    }
    async fn query(
        &self,
        relays: &[charter_sys::relay::RelayUrl],
        filter: charter_sys::relay::Filter,
    ) -> Result<Vec<charter_primitives::NostrEvent>, charter_sys::relay::RelayIoError> {
        self.reads.lock().unwrap().push("query");
        self.inner.query(relays, filter).await
    }
    async fn query_window(
        &self,
        relays: &[charter_sys::relay::RelayUrl],
        filter: charter_sys::relay::Filter,
    ) -> Result<charter_sys::relay::WindowRead, charter_sys::relay::RelayIoError> {
        self.reads.lock().unwrap().push("window");
        let complete = self.complete.load(std::sync::atomic::Ordering::Relaxed);
        Ok(charter_sys::relay::WindowRead {
            events: self.inner.query(relays, filter).await?,
            complete,
            // A short read here stands for one second the relay was too
            // full to serve.
            flooded: if complete {
                Vec::new()
            } else {
                vec![("wss://r".into(), NOW - 60)]
            },
        })
    }
}

/// `since` stands for a window read in full: while no relay gets to the end
/// of it, the next poll asks for the same window again.
#[tokio::test]
async fn a_window_no_relay_read_in_full_is_asked_for_again() {
    let guardian = TestGuardian::new();
    let relay = ShortRelay {
        inner: Default::default(),
        complete: Default::default(),
        reads: Default::default(),
    };
    let t = charter_transport::CharterTransport::new(
        relay.clone(),
        ScriptedEntropy::new(7),
        [0x07; 32],
        guardian.pubkey(),
        vec!["wss://r".into()],
    );
    let b = Broker::new(
        MockSystem::new(NOW),
        charter_spine::CharterTransportAdapter::new(t),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        ALICE,
    );
    let counts = b.poll_once().await;
    assert!(counts.window_incomplete);
    assert_eq!(counts.flooded_seconds, 1, "a flooded second is reported");
    // The inbox is read once a poll, not once per kind.
    assert_eq!(*relay.reads.lock().unwrap(), ["window"]);
    assert_eq!(b.cursor(), NOW - CLAUSE_WRAP_MAX_AGE_SECS);

    relay
        .complete
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let counts = b.poll_once().await;
    assert!(!counts.window_incomplete);
    assert_eq!(counts.flooded_seconds, 0);
    assert_eq!(b.cursor(), NOW - MAX_JITTER_SECS);
}

/// The last good poll is kept across a restart: a broker given it back asks
/// for two days, not thirty. A stamp ahead of the clock is not trusted.
#[tokio::test]
async fn a_restored_last_good_poll_spares_the_long_lookback() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.poll_once().await;
    let kept = b.last_ok_poll().expect("a good poll is recorded");
    assert_eq!(kept, NOW);

    let fresh = broker(&guardian);
    assert_eq!(fresh.cursor(), NOW - CLAUSE_WRAP_MAX_AGE_SECS);
    fresh.restore_last_ok_poll(kept);
    assert_eq!(fresh.cursor(), NOW - MAX_JITTER_SECS);

    let ahead = broker(&guardian);
    ahead.restore_last_ok_poll(NOW + 60);
    assert_eq!(ahead.last_ok_poll(), None);
    assert_eq!(ahead.cursor(), NOW - CLAUSE_WRAP_MAX_AGE_SECS);
}

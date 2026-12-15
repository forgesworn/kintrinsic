//! RELEASE (31116) on the Linux warden — the guardian's remote unpair (S7,
//! review 2026-08-07).
//!
//! `poll_releases` and `verify_release` had existed since the Android warden
//! was written, and nothing in the spine or charterd ever called them. A
//! guardian pressing "Disconnect" in Kintrinsic published a perfectly valid,
//! perfectly signed release into a void: the laptop stayed managed forever
//! while the app showed the device as gone. The direction was fail-closed — a
//! ward gained nothing by it — but a management function that silently does
//! nothing is a promise the product does not keep.
//!
//! These tests are the other half of that: they prove the release now LANDS,
//! and that all the ways it must be refused still refuse it.

#![cfg(feature = "mock")]

use charter_primitives::{kinds, NostrEvent, PubKey};
use charter_sys::persistence::{ChildClauseStore, PairingStore};
use charter_sys::{MockSystem, SystemLayer};
use charter_transport::ScriptedEntropy;
use charter_verify::test_support::{sign_event, TestGuardian};
use charterd::ports::NullEventSink;
use charterd::{Broker, EnactorRegistry, MockTransport};
use serde_json::json;

const NOW: u64 = 1_700_001_000;
const PAIRED_AT: u64 = 1_700_000_000;
const SUBJECT: PubKey = PubKey::from_bytes([0xBB; 32]);

fn machine_pk() -> PubKey {
    PubKey::from_bytes([0x42; 32])
}

fn broker(guardian: &TestGuardian) -> Broker<MockSystem, MockTransport, ScriptedEntropy> {
    let b = Broker::new(
        MockSystem::new(NOW),
        MockTransport::new(guardian.pubkey(), machine_pk()),
        ScriptedEntropy::new(1),
        EnactorRegistry::new(),
        Box::new(NullEventSink),
        SUBJECT,
    );
    // A pinned pairing, and a clause under it — the state a release destroys.
    b.sys()
        .pairing()
        .save(
            &json!({
                "guardian_pubkey": guardian.pubkey().to_hex(),
                "relays": ["wss://relay.example"],
                "machine": machine_pk().to_hex(),
                "subject_pubkey": SUBJECT.to_hex(),
                "audit_transparency": false,
                "paired_at": PAIRED_AT,
            })
            .to_string(),
        )
        .expect("pairing saved");
    b.sys()
        .child_clauses()
        .put_child_clause(&SUBJECT.to_hex(), 1, PAIRED_AT + 1, "{\"v\":1}")
        .expect("clause stored");
    b
}

fn release_event(g: &TestGuardian, machine: PubKey, issued_at: u64) -> NostrEvent {
    let content = json!({ "v": 1, "machine": machine.to_hex(), "issuedAt": issued_at }).to_string();
    sign_event(
        &g.signer,
        kinds::CHARTER_DEVICE_RELEASE,
        issued_at,
        vec![kinds::marker_tag()],
        content,
    )
}

/// The ward's stored clauses after a release, but for the record of used
/// gift ids, which a release keeps (every gift in it retired).
fn rules_left(b: &Broker<MockSystem, MockTransport, ScriptedEntropy>) -> Vec<u16> {
    b.sys()
        .child_clauses()
        .clauses_for(&SUBJECT.to_hex())
        .unwrap()
        .clauses
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| *k != charter_proto::PENDING_GIFTS_STORE_KEY)
        .collect()
}

fn still_managed(b: &Broker<MockSystem, MockTransport, ScriptedEntropy>) -> bool {
    b.sys().pairing().load().ok().flatten().is_some()
}

#[tokio::test]
async fn a_guardian_release_unpairs_the_device_and_forgets_its_clauses() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), NOW),
        guardian.pubkey(),
    );

    let counts = b.poll_once().await;

    assert!(counts.released, "the caller must be told to stand down");
    assert!(!still_managed(&b), "the pairing is gone");
    assert!(
        rules_left(&b).is_empty(),
        "and so are the rules it carried — a released device enforces nothing"
    );
}

/*
 * THE replay that was found live on 2026-07-22 (issue #49 sibling): a device
 * re-paired to the SAME guardian kept getting un-paired by its own earlier
 * release, redelivered inside the relay lookback window. The pairing epoch is
 * the floor.
 */
#[tokio::test]
async fn a_release_predating_the_current_pairing_is_refused() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), PAIRED_AT - 1),
        guardian.pubkey(),
    );

    let counts = b.poll_once().await;

    assert!(!counts.released);
    assert!(still_managed(&b), "a stale decision must not unpair us");
}

#[tokio::test]
async fn a_release_issued_after_the_pairing_epoch_still_lands() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), PAIRED_AT + 5),
        guardian.pubkey(),
    );
    assert!(b.poll_once().await.released);
}

#[tokio::test]
async fn a_release_signed_by_anyone_else_is_refused() {
    let guardian = TestGuardian::new();
    // A DIFFERENT seed — `TestGuardian::new()` is the pinned one, every time.
    let stranger = TestGuardian::from_seed(0x5a);
    let b = broker(&guardian);
    // Sealed and delivered as if by the guardian — the SEAL author is not the
    // thing that authorises this; the inner signature is.
    b.transport().deliver_release(
        release_event(&stranger, machine_pk(), NOW),
        guardian.pubkey(),
    );

    assert!(!b.poll_once().await.released);
    assert!(still_managed(&b));
}

#[tokio::test]
async fn a_release_addressed_to_a_different_machine_is_refused() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let someone_elses = PubKey::from_bytes([0x99; 32]);
    b.transport().deliver_release(
        release_event(&guardian, someone_elses, NOW),
        guardian.pubkey(),
    );

    assert!(!b.poll_once().await.released);
    assert!(
        still_managed(&b),
        "a sibling's release is not ours to honour"
    );
}

#[tokio::test]
async fn a_long_delayed_release_is_refused_as_stale() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let ancient = NOW - charter_verify::RELEASE_FRESHNESS_SECS - 1;
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), ancient),
        guardian.pubkey(),
    );

    assert!(!b.poll_once().await.released);
    assert!(still_managed(&b));
}

/*
 * A release and a clause arriving in the same round. The release wins and the
 * round stops: writing the guardian's rules back into a store we just emptied
 * would leave a device that is unpaired and still carrying policy, with
 * nobody left who could lift it.
 */
#[tokio::test]
async fn a_clause_in_the_same_round_as_a_release_is_not_ingested() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let clause = sign_event(
        &guardian.signer,
        kinds::CHARTER_DEVICE_CLAUSE,
        NOW,
        vec![kinds::marker_tag()],
        json!({
            "v": 1,
            "kind": "budget",
            "issuedAt": NOW,
            "subject": SUBJECT.to_hex(),
            "body": { "v": 1, "dailyMinutes": 60, "tz": "UTC" },
        })
        .to_string(),
    );
    b.transport().deliver_clause(clause, guardian.pubkey());
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), NOW),
        guardian.pubkey(),
    );

    let counts = b.poll_once().await;

    assert!(counts.released);
    assert_eq!(
        counts.clauses_accepted, 0,
        "no rules land on a freed device"
    );
    assert!(rules_left(&b).is_empty());
}

#[tokio::test]
async fn an_ordinary_round_reports_no_release() {
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    assert!(!b.poll_once().await.released);
    assert!(still_managed(&b));
}

/// What a release clears on Linux: every ward's clauses and floors, the
/// machine-wide clauses (web rules) and their floors, and every gift still
/// waiting, which is retired rather than forgotten so a re-paired device
/// cannot apply it.
#[tokio::test]
async fn a_release_clears_every_clause_and_floor_and_retires_waiting_gifts() {
    use charter_sys::persistence::ClauseStore;
    let guardian = TestGuardian::new();
    let b = broker(&guardian);
    let subject = SUBJECT.to_hex();
    let gift = json!({
        "v": 1, "issuedAt": NOW - 10, "id": "g1", "minutes": 15, "expiresAt": NOW + 3600,
    });
    assert!(charter_spine::gifts::record_pending_gift(
        b.sys().child_clauses(),
        &subject,
        &gift,
        NOW
    )
    .unwrap());
    b.sys()
        .clauses()
        .put_clause(3, PAIRED_AT + 1, "{\"v\":1}")
        .expect("web rules stored");
    b.transport().deliver_release(
        release_event(&guardian, machine_pk(), NOW),
        guardian.pubkey(),
    );

    assert!(b.poll_once().await.released);

    let cs = b.sys().child_clauses();
    assert!(charter_spine::gifts::live_gifts(cs, &subject, NOW).is_empty());
    assert_eq!(cs.highest_issued_at(&subject, 1).unwrap(), None);
    assert!(
        !charter_spine::gifts::record_pending_gift(cs, &subject, &gift, NOW).unwrap(),
        "the released gift's id is kept, so a replay is not filed again"
    );
    assert_eq!(b.sys().clauses().get_clause(3).unwrap(), None);
    assert_eq!(b.sys().clauses().highest_issued_at(3).unwrap(), None);
}

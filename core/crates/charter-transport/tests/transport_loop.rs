//! The full mocked transport loop driving `charter-verify`: a guardian-signed
//! grant/clause is delivered gift-wrapped, unwrapped, and authenticated; a
//! hostile relay can deliver forged events but they are rejected; audit content
//! is always empty.

#![cfg(feature = "mock")]

use charter_primitives::{Nonce, NostrEvent, PubKey, ReqId};
use charter_proto::{ClauseKind, OpType};
use charter_sys::persistence::{MockConsumedIdStore, MockDisk};
use charter_sys::relay::MockRelayTransport;
use charter_transport::nip59::{self, Rumor, WrapRandomness};
use charter_transport::{CharterTransport, ScriptedEntropy, TransportError};
use charter_verify::test_support::{ClauseBuilder, GrantBuilder, TestGuardian};
use charter_verify::{verify_clause, verify_grant, ClauseError, VerifyError, VerifyParams};

const NOW: u64 = 1_700_001_000;

fn secret(b: u8) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[31] = b;
    s
}

fn rid() -> ReqId {
    ReqId::from_bytes([0xA1; 32])
}
fn non() -> Nonce {
    Nonce::from_bytes([0xB2; 32])
}

/// A guardian (or attacker) at `author_sk` seals `ev` and wraps it to `recipient`.
fn deliver(
    relay: &MockRelayTransport,
    ev: &NostrEvent,
    author_sk: &[u8; 32],
    recipient: &PubKey,
    salt: u8,
) {
    let rumor = Rumor::from_signed_event(ev);
    let r = WrapRandomness {
        ephemeral_secret: secret(salt | 0x40),
        seal_nonce: [salt; 32],
        wrap_nonce: [salt.wrapping_add(1); 32],
        seal_created_at: NOW,
        wrap_created_at: NOW,
    };
    let wrap = nip59::wrap(&rumor, author_sk, recipient.as_bytes(), &r).unwrap();
    relay.inject(wrap);
}

fn transport(
    relay: MockRelayTransport,
    machine_sk: [u8; 32],
    guardian_pk: PubKey,
) -> CharterTransport<MockRelayTransport, ScriptedEntropy> {
    CharterTransport::new(
        relay,
        ScriptedEntropy::new(7),
        machine_sk,
        guardian_pk,
        vec!["wss://r".into()],
    )
}

#[tokio::test]
async fn golden_grant_delivered_and_verified() {
    let guardian = TestGuardian::new();
    let guardian_sk = secret(0x11);
    let machine_sk = secret(0x22);
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    let grant_ev = GrantBuilder::install_allow(rid(), non()).build(&guardian);
    deliver(&relay, &grant_ev, &guardian_sk, &machine_pk, 0x01);

    let t = transport(relay, machine_sk, guardian.pubkey());
    let grants = t.poll_grants(0, NOW).await.unwrap();
    assert_eq!(grants.len(), 1);

    let store = MockConsumedIdStore::new(MockDisk::new());
    let gpk = guardian.pubkey();
    let vp = VerifyParams {
        pinned_guardian: &gpk,
        expected_req_id: &rid(),
        expected_nonce: &non(),
        expected_op: OpType::InstallFlatpak,
        now: NOW,
    };
    assert!(verify_grant(&grants[0].grant, &vp, &store).is_ok());
}

#[tokio::test]
async fn loop_hostile_relay_cannot_forge_grant() {
    // An attacker seals a self-signed grant and the relay serves it. It is
    // delivered, but verification against the pinned guardian rejects it.
    let guardian = TestGuardian::new();
    let attacker = TestGuardian::from_seed(0x99);
    let attacker_sk = secret(0x99);
    let machine_sk = secret(0x22);
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    let forged = GrantBuilder::install_allow(rid(), non()).build(&attacker);
    deliver(&relay, &forged, &attacker_sk, &machine_pk, 0x02);

    let t = transport(relay, machine_sk, guardian.pubkey());
    let grants = t.poll_grants(0, NOW).await.unwrap();
    assert_eq!(grants.len(), 1, "the forged grant IS delivered");

    let store = MockConsumedIdStore::new(MockDisk::new());
    let gpk = guardian.pubkey();
    let vp = VerifyParams {
        pinned_guardian: &gpk,
        expected_req_id: &rid(),
        expected_nonce: &non(),
        expected_op: OpType::InstallFlatpak,
        now: NOW,
    };
    assert_eq!(
        verify_grant(&grants[0].grant, &vp, &store),
        Err(VerifyError::UntrustedSigner),
        "but a hostile relay can never forge a grant the device accepts"
    );
}

#[tokio::test]
async fn loop_hostile_relay_cannot_set_schedule() {
    let guardian = TestGuardian::new();
    let attacker = TestGuardian::from_seed(0x99);
    let attacker_sk = secret(0x99);
    let machine_sk = secret(0x22);
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    let forged = ClauseBuilder::schedule(9999).build(&attacker); // "always allow" forgery
    deliver(&relay, &forged, &attacker_sk, &machine_pk, 0x03);

    let t = transport(relay, machine_sk, guardian.pubkey());
    let clauses = t.poll_clauses(0, NOW).await.unwrap();
    assert_eq!(clauses.len(), 1, "the forged clause IS delivered");

    let gpk = guardian.pubkey();
    assert_eq!(
        verify_clause(&clauses[0].clause, &gpk, ClauseKind::Schedule, None, NOW),
        Err(ClauseError::UntrustedSigner),
        "a hostile relay can never set the schedule"
    );
}

#[tokio::test]
async fn audit_content_always_empty() {
    let guardian = TestGuardian::new();
    let guardian_sk = secret(0x11);
    let machine_sk = secret(0x22);

    let relay = MockRelayTransport::new();
    let t = transport(relay.clone(), machine_sk, guardian.pubkey());
    t.emit_audit(vec![vec!["outcome".into(), "enacted".into()]], NOW)
        .await;

    // The guardian unwraps the audit wrap; its rumor content must be empty.
    let filter = charter_sys::relay::Filter {
        kinds: vec![charter_primitives::kinds::GIFT_WRAP],
        ..Default::default()
    };
    use charter_sys::relay::RelayTransport;
    let wraps = relay.query(&["wss://r".into()], filter).await.unwrap();
    assert_eq!(wraps.len(), 1);
    let rumor = nip59::unwrap(&wraps[0], &guardian_sk, NOW, nip59::MAX_JITTER_SECS).unwrap();
    assert_eq!(rumor.kind, charter_primitives::kinds::CHARTER_DEVICE_AUDIT);
    assert_eq!(rumor.content, "", "audit content must always be empty");
}

#[tokio::test]
async fn offline_poll_returns_nothing() {
    let guardian = TestGuardian::new();
    let machine_sk = secret(0x22);
    let relay = MockRelayTransport::new();
    let t = transport(relay, machine_sk, guardian.pubkey());
    assert!(t.poll_grants(0, NOW).await.unwrap().is_empty());
}

/// Scan-to-pair: the guardian offers to be pinned, echoing the one-time token
/// from the ward's on-screen QR. The ward polls it back and — crucially —
/// learns WHO sealed it, which is the only key it may safely pin.
#[tokio::test]
async fn pair_offer_round_trips_and_reports_the_seal_author() {
    let guardian_sk = secret(0x31);
    let machine_sk = secret(0x32);
    let guardian_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&guardian_sk).unwrap());
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    // The guardian's transport seals AS the guardian and addresses the ward.
    let guardian_side = transport(relay.clone(), guardian_sk, machine_pk);
    let ward_side = transport(relay, machine_sk, guardian_pk);

    let token = "ab".repeat(16);
    guardian_side.send_pair_offer(&token, NOW).await;

    let got = ward_side.poll_pair_offers(0, NOW).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].offer.token, token);
    assert_eq!(
        got[0].seal_author, guardian_pk,
        "the ward must learn the real sealing key, not a payload claim"
    );
}

/// Junk posted to an unpaired ward's open mailbox is dropped, not fatal.
#[tokio::test]
async fn a_malformed_pair_offer_is_ignored() {
    let guardian_sk = secret(0x41);
    let machine_sk = secret(0x42);
    let guardian_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&guardian_sk).unwrap());
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    let ward_side = transport(relay.clone(), machine_sk, guardian_pk);

    // A well-formed wrap carrying a PAIR_OFFER whose token is nonsense.
    let rumor = Rumor {
        id: None,
        pubkey: guardian_pk,
        created_at: NOW,
        kind: charter_primitives::kinds::CHARTER_DEVICE_PAIR_OFFER,
        tags: vec![charter_primitives::kinds::marker_tag()],
        content: r#"{"token":"nope","relays":["wss://r"],"ts":1}"#.to_string(),
        sig: None,
    };
    let r = WrapRandomness {
        ephemeral_secret: secret(0x77),
        seal_nonce: [0x51; 32],
        wrap_nonce: [0x52; 32],
        seal_created_at: NOW,
        wrap_created_at: NOW,
    };
    relay.inject(nip59::wrap(&rumor, &guardian_sk, machine_pk.as_bytes(), &r).unwrap());

    assert!(ward_side.poll_pair_offers(0, NOW).await.unwrap().is_empty());
}

/// The recipient key in a wrap's `p` tag is public, so anyone — the ward
/// included — can publish junk wraps at it. The inbound cap used to sit at 256
/// and was applied in delivery order BEFORE any unwrap, so a few hundred junk
/// wraps ahead of a genuine one hid it from every poll: no stand-down, no
/// tightened schedule, no release ever reached the device again.
#[tokio::test]
async fn a_junk_wrap_flood_cannot_crowd_out_the_guardians_grant() {
    let guardian = TestGuardian::new();
    let guardian_sk = secret(0x11);
    let attacker_sk = secret(0x66);
    let machine_sk = secret(0x22);
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());

    let relay = MockRelayTransport::new();
    // 300 junk wraps delivered FIRST (relays serve newest-first; the mock
    // serves in injection order) — more than the old cap of 256.
    let junk = GrantBuilder::install_allow(rid(), non()).build(&guardian);
    for i in 0u16..300 {
        let mut eph = [0u8; 32];
        eph[29] = 0x40;
        eph[30] = (i >> 8) as u8;
        eph[31] = i as u8;
        let mut nonce = [0u8; 32];
        nonce[0] = (i >> 8) as u8;
        nonce[1] = i as u8;
        let r = WrapRandomness {
            ephemeral_secret: eph,
            seal_nonce: nonce,
            wrap_nonce: nonce,
            seal_created_at: NOW,
            wrap_created_at: NOW,
        };
        let wrap = nip59::wrap(
            &Rumor::from_signed_event(&junk),
            &attacker_sk,
            machine_pk.as_bytes(),
            &r,
        )
        .unwrap();
        relay.inject(wrap);
    }
    let grant_ev = GrantBuilder::install_allow(rid(), non()).build(&guardian);
    deliver(&relay, &grant_ev, &guardian_sk, &machine_pk, 0x01);

    let t = transport(relay, machine_sk, guardian.pubkey());
    let grants = t.poll_grants(0, NOW).await.unwrap();
    let guardian_seal = PubKey::from_bytes(charter_crypto::xonly_pubkey(&guardian_sk).unwrap());
    assert!(
        grants.iter().any(|g| g.seal_author == guardian_seal),
        "the guardian's wrap was examined despite {} junk wraps ahead of it",
        grants.len() - 1
    );
}

/// B4: an all-zero machine secret is not a valid secp256k1 scalar, and
/// `try_new` must report it rather than let the caller abort the process —
/// a corrupted/zero-filled stored secret must leave the daemon able to keep
/// enforcing cached clauses.
#[test]
fn try_new_rejects_an_all_zero_machine_secret() {
    let relay = MockRelayTransport::new();
    let guardian = TestGuardian::new();
    let err = CharterTransport::try_new(
        relay,
        ScriptedEntropy::new(1),
        [0u8; 32],
        guardian.pubkey(),
        vec!["wss://r".into()],
    )
    .err();
    assert_eq!(err, Some(TransportError::BadMachineSecret));
}

/// RELEASE and SCREEN_LOCK_RESET wraps come back from one query, each sorted
/// to its own list, and match what the single-kind polls return; a clause in
/// the same window is in neither.
#[tokio::test]
async fn device_commands_sort_releases_and_screen_lock_resets_from_one_query() {
    use charter_primitives::kinds;
    use charter_verify::test_support::sign_event;

    let guardian = TestGuardian::new();
    let guardian_sk = secret(0x11);
    let machine_sk = secret(0x22);
    let machine_pk = PubKey::from_bytes(charter_crypto::xonly_pubkey(&machine_sk).unwrap());
    let relay = MockRelayTransport::new();

    let release = sign_event(
        &guardian.signer,
        kinds::CHARTER_DEVICE_RELEASE,
        NOW,
        vec![kinds::marker_tag()],
        format!(
            "{{\"v\":1,\"machine\":\"{}\",\"issuedAt\":{NOW}}}",
            machine_pk.to_hex()
        ),
    );
    let reset = sign_event(
        &guardian.signer,
        kinds::CHARTER_DEVICE_SCREEN_LOCK_RESET,
        NOW,
        vec![kinds::marker_tag()],
        format!(
            "{{\"v\":1,\"id\":\"00112233445566778899aabbccddeeff\",\"machine\":\"{}\",\"issuedAt\":{NOW},\"epk\":\"{}\",\"newPinSealed\":\"AqGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGh\"}}",
            machine_pk.to_hex(),
            "cd".repeat(32)
        ),
    );
    let clause = ClauseBuilder::schedule(NOW).build(&guardian);
    deliver(&relay, &release, &guardian_sk, &machine_pk, 0x01);
    deliver(&relay, &reset, &guardian_sk, &machine_pk, 0x03);
    deliver(&relay, &clause, &guardian_sk, &machine_pk, 0x05);

    let t = transport(relay, machine_sk, guardian.pubkey());
    let both = t.poll_device_commands(0, NOW).await.unwrap();
    assert_eq!(both.releases.len(), 1);
    assert_eq!(both.releases[0].0.id, release.id);
    assert_eq!(both.screen_lock_resets.len(), 1);
    assert_eq!(both.screen_lock_resets[0].0.id, reset.id);
    assert_eq!(both.screen_lock_resets[0].1, guardian.pubkey());

    let resets = t.poll_screen_lock_resets(0, NOW).await.unwrap();
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0.id, reset.id);
    assert_eq!(t.poll_releases(0, NOW).await.unwrap().len(), 1);
}

/// Records every filter it is asked for.
#[derive(Clone, Default)]
struct RecordingRelay(std::sync::Arc<std::sync::Mutex<Vec<charter_sys::relay::Filter>>>);

#[async_trait::async_trait]
impl charter_sys::relay::RelayTransport for RecordingRelay {
    async fn publish(
        &self,
        _relays: &[String],
        _ev: NostrEvent,
    ) -> Vec<(String, charter_sys::relay::PublishOutcome)> {
        Vec::new()
    }
    async fn query(
        &self,
        _relays: &[String],
        filter: charter_sys::relay::Filter,
    ) -> Result<Vec<NostrEvent>, charter_sys::relay::RelayIoError> {
        self.0.lock().unwrap().push(filter);
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn wrap_queries_ask_for_nothing_past_the_jitter_bound() {
    let relay = RecordingRelay::default();
    let t = CharterTransport::new(
        relay.clone(),
        ScriptedEntropy::new(7),
        secret(0x11),
        TestGuardian::new().pubkey(),
        vec!["wss://r".into()],
    );
    let _ = t.poll_clauses(NOW - 10, NOW).await;
    let _ = t.poll_pair_offers(NOW - 10, NOW).await;
    let seen = relay.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    for f in seen {
        assert_eq!(f.until, Some(NOW + nip59::MAX_JITTER_SECS));
    }
}

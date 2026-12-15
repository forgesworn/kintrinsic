//! Gifts are additive, so every accepted gift must reach the warden, even
//! when a second one replaces the first in the clause slot before a tick.

#![cfg(feature = "mock")]

use charter_primitives::PubKey;
use charter_spine::gifts::{live_gifts, retire_gift};
use charter_spine::ports::NullEventSink;
use charter_spine::{Broker, EnactorRegistry, MockTransport};
use charter_sys::{MockSystem, SystemLayer};
use charter_transport::ScriptedEntropy;
use charter_verify::test_support::{ClauseBuilder, TestGuardian};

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

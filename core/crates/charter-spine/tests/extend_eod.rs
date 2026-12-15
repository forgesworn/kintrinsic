//! A `time.extend` grant's today-only cap comes from the ward's own policy.
//! The broker files a guardian's budget in the ward's per-child slot, so the
//! end-of-day must be read from there, not from the machine-wide store.

#![cfg(feature = "mock")]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use charter_primitives::PubKey;
use charter_proto::OpType;
use charter_spine::enactor::{EnactContext, EnactOutcome, Enactor};
use charter_spine::error::EnactError;
use charter_spine::lifecycle::RequestState;
use charter_spine::ports::NullEventSink;
use charter_spine::{Broker, EnactorRegistry, MockTransport};
use charter_sys::MockSystem;
use charter_transport::ScriptedEntropy;
use charter_verify::test_support::{ClauseBuilder, GrantBuilder, TestGuardian};
use charter_verify::VerifiedGrant;
use serde_json::json;

/// 15:00 in New York on 14 January 2026 (20:00 UTC).
const NOW: u64 = 1_768_420_800;
/// The next New York midnight, 05:00 UTC on 15 January.
const NY_EOD: i64 = 1_768_453_200;

#[derive(Clone, Default)]
struct SeenEod(Arc<Mutex<Option<Option<i64>>>>);

#[async_trait]
impl Enactor for SeenEod {
    fn op(&self) -> OpType {
        OpType::TimeExtend
    }
    async fn enact(
        &self,
        _grant: &VerifiedGrant,
        ctx: &EnactContext,
    ) -> Result<EnactOutcome, EnactError> {
        *self.0.lock().unwrap() = Some(ctx.eod_unix);
        Ok(EnactOutcome { detail: None })
    }
}

#[tokio::test]
async fn extension_eod_uses_the_wards_per_child_budget() {
    let guardian = TestGuardian::new();
    let ward = PubKey::from_bytes([0xBB; 32]);
    let seen = SeenEod::default();
    let mut reg = EnactorRegistry::new();
    reg.register(Box::new(seen.clone()));
    let b = Broker::new(
        MockSystem::new(NOW),
        MockTransport::new(guardian.pubkey(), PubKey::from_bytes([0x42; 32])),
        ScriptedEntropy::new(1),
        reg,
        Box::new(NullEventSink),
        ward,
    );

    // The guardian's budget, with no subject: filed under the sole ward.
    let budget = ClauseBuilder::budget(NOW - 60)
        .body(json!({"v": 1, "tz": "America/New_York", "dailyMinutes": 60, "issuedAt": NOW - 60}))
        .build(&guardian);
    b.transport().deliver_clause(budget, guardian.pubkey());
    assert_eq!(b.poll_once().await.clauses_accepted, 1);

    b.submit(OpType::TimeExtend, json!({"minutes": 15}), None)
        .await
        .unwrap();
    let rec = b.status("").remove(0);
    let grant = GrantBuilder::install_allow(rec.req_id, rec.nonce)
        .op(OpType::TimeExtend)
        .params(json!({"minutesGranted": 15, "limitHit": "budget"}))
        .ts(NOW)
        .exp(NY_EOD as u64)
        .build(&guardian);
    b.transport().deliver_grant(grant, guardian.pubkey());
    b.poll_once().await;

    assert_eq!(
        b.status(&rec.req_id.to_hex())[0].state,
        RequestState::Enacted
    );
    assert_eq!(*seen.0.lock().unwrap(), Some(Some(NY_EOD)));
}

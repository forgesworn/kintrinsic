//! `verify_clause` — authenticate a standing schedule/budget clause against the
//! pinned guardian's inner NIP-01 signature AND author, with per-kind monotonic
//! `issuedAt` rollback protection. A hostile relay can delay/drop a clause but
//! can never forge one or roll it back. The body is left opaque (Phase 6 parses
//! the schedule/budget shape).

use charter_primitives::{NostrEvent, PubKey};
use charter_proto::{ClauseKind, ClausePayload};

use crate::event::{event_id, signature_is_valid};

// M5 NOTE: a clause freshness/age bound is intentionally NOT enforced here. The
// design is fail-safe-offline — a managed device may run with a lagging/leading
// clock (dead RTC, pre-NTP boot), so a `now`-based skew gate would wrongly reject
// legitimately-signed guardian clauses and silently block tightening/revocation.
// Rollback is covered by the durable per-kind monotonic `issuedAt` (the precise
// floor after the first clause); the first-seen replay window is low risk
// (no-clause = unlocked-by-default, and the guardian's real clause always wins on
// `issuedAt`). A durable issuedAt floor is the complete fix (deferred).

/// How far a clause's `issuedAt` may precede the current pairing's
/// `paired_at` and still be taken: two days, for the guardian's clock and a
/// clause signed while the pairing was being made.
pub const CLAUSE_PAIRING_GRACE_SECS: u64 = 2 * 24 * 60 * 60;

/// Whether a clause issued at `issued_at` belongs to an earlier pairing than
/// the one made at `paired_at` (more than [`CLAUSE_PAIRING_GRACE_SECS`]
/// before it), and must be refused. Wardens look back 30 days for clauses, so
/// a re-paired device would otherwise be fed its earlier pairing's rules.
/// `paired_at == 0` (unknown) refuses nothing.
///
/// The floor's base is `min(paired_at, now)`: `paired_at` is the device's own
/// clock at pairing (no guardian-signed time is kept with the pairing), and a
/// clock that was days fast then would otherwise leave it in the future and
/// refuse every clause once the clock was put right.
pub fn clause_predates_pairing(issued_at: u64, paired_at: u64, now: u64) -> bool {
    issued_at.saturating_add(CLAUSE_PAIRING_GRACE_SECS) < paired_at.min(now)
}

/// An authenticated clause. Fields are private; only [`verify_clause`] builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedClause {
    kind: ClauseKind,
    issued_at: u64,
    body: serde_json::Value,
}

impl VerifiedClause {
    /// The clause type.
    pub fn kind(&self) -> ClauseKind {
        self.kind
    }
    /// The clause `issuedAt` (drives rollback protection).
    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }
    /// The opaque clause body (Phase 6 parses schedule/budget).
    pub fn body(&self) -> &serde_json::Value {
        &self.body
    }
}

/// Why a clause was rejected. Every `Err` means "do not cache / enforce this".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClauseError {
    /// Wrong kind, unparseable payload.
    Malformed,
    /// Event-id integrity or schnorr signature failed.
    BadSignature,
    /// The author is not the pinned guardian.
    UntrustedSigner,
    /// `issuedAt` was at or below the highest already seen (rollback).
    StaleIssuedAt,
    /// The payload kind did not match the expected kind.
    BadShape,
}

/// Authenticate a CLAUSE event. `prev_issued_at` is the highest `issuedAt`
/// previously accepted for `kind` (None if never). Order: malformed → kind
/// match → event-id integrity → signature → pinned author → monotonic issuedAt.
pub fn verify_clause(
    event: &NostrEvent,
    pinned_guardian: &PubKey,
    kind: ClauseKind,
    prev_issued_at: Option<u64>,
    _now: u64,
) -> Result<VerifiedClause, ClauseError> {
    if event.kind != charter_primitives::kinds::CHARTER_DEVICE_CLAUSE {
        return Err(ClauseError::Malformed);
    }
    let payload = ClausePayload::from_json(&event.content).map_err(|_| ClauseError::Malformed)?;

    if payload.kind != kind {
        return Err(ClauseError::BadShape);
    }

    if event_id(event) != event.id {
        return Err(ClauseError::BadSignature);
    }
    if !signature_is_valid(event) {
        return Err(ClauseError::BadSignature);
    }
    if &event.pubkey != pinned_guardian {
        return Err(ClauseError::UntrustedSigner);
    }

    // Monotonic rollback protection (the precise floor once a clause is cached).
    if let Some(prev) = prev_issued_at {
        if payload.issued_at <= prev {
            return Err(ClauseError::StaleIssuedAt);
        }
    }

    Ok(VerifiedClause {
        kind: payload.kind,
        issued_at: payload.issued_at,
        body: payload.body,
    })
}

#[cfg(test)]
mod pairing_floor_tests {
    use super::*;

    #[test]
    fn clause_more_than_two_days_before_pairing_is_refused() {
        let paired = 1_700_000_000;
        let now = paired + 60;
        assert!(!clause_predates_pairing(paired, paired, now));
        assert!(!clause_predates_pairing(
            paired - CLAUSE_PAIRING_GRACE_SECS,
            paired,
            now
        ));
        assert!(clause_predates_pairing(
            paired - CLAUSE_PAIRING_GRACE_SECS - 1,
            paired,
            now
        ));
        assert!(!clause_predates_pairing(1, 0, now));
    }

    /// Paired with a clock five days fast, then put right: a clause issued
    /// now, after the real pairing, must be taken.
    #[test]
    fn a_pairing_stamped_by_a_fast_clock_does_not_refuse_todays_clauses() {
        let now = 1_700_000_000;
        let paired = now + 5 * 24 * 60 * 60;
        assert!(!clause_predates_pairing(now - 60, paired, now));
        assert!(clause_predates_pairing(
            now - CLAUSE_PAIRING_GRACE_SECS - 1,
            paired,
            now
        ));
    }
}

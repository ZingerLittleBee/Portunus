//! 016 US2 (T019, research.md R-002) — deployment-attempt minting.
//!
//! One attempt id per deploy/replay, minted here so every producer
//! (operator push single/multi-target, reconnect replay) shares the
//! same shape: a ULID that doubles as the wire `request_id` AND the
//! persisted `rules.current_attempt_id` fence. Status frames whose
//! `request_id` does not equal the persisted current attempt are
//! late/stale and get rejected (grpc/service.rs status fencing).

use portunus_core::RequestId;

/// Mint a fresh attempt id. The caller must persist it on the rule
/// (`ServerRuleStore::set_current_attempt` + durable upsert) BEFORE the
/// frame carrying it is enqueued — the fence only works if the stored
/// id is at least as new as anything on the wire.
#[must_use]
pub fn mint() -> String {
    RequestId::new().to_string()
}

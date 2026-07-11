//! 016-deployment-roster-foundations — the `RuleDeployment` command
//! surface (contracts/rule-deployment.md).
//!
//! This module is becoming the only code allowed to mutate rule lifecycle
//! state or produce rule runtime effects. This slice lands the retirement
//! core (`retire`); `deploy` / `reconcile` / `apply_status` /
//! `ingest_stats` migrate here in the US2 phase of the same feature.

pub mod attempt;
pub mod retire;

pub use retire::{CommittedRetirementBatch, RetireCause, RetirementEntry};

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use portunus_core::ClientId;

/// 016 US2 (T023, ADR 0004): per-Client deployment serialization.
///
/// Every operation that both mutates the rule index for a client AND
/// enqueues a frame on its control stream — push (operator/cli.rs),
/// retirement effects (retire::execute), reconnect replay
/// (grpc/service.rs) — runs its critical section under this lock, so
/// interleavings like "replay reads the rule list, retirement enqueues
/// REMOVE, replay re-pushes the retired rule" cannot produce a frame
/// order that resurrects a retired rule or deploys into a range whose
/// REMOVE is still behind it. The lock covers index-mutation + enqueue
/// only, never an ack wait, so pushes to one client still overlap on
/// the wire.
///
/// Entries are never evicted — the map is bounded by the number of
/// distinct clients seen since startup, which is operator-bounded.
#[derive(Debug, Default, Clone)]
pub struct ClientDeployLocks {
    inner: Arc<StdMutex<HashMap<ClientId, Arc<tokio::sync::Mutex<()>>>>>,
}

impl ClientDeployLocks {
    /// Take the client's deployment lock. The guard is `Owned` so
    /// callers can hold it across awaits without borrowing `self`.
    pub async fn acquire(&self, client_id: ClientId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.inner.lock().expect("deploy-lock map poisoned");
            Arc::clone(map.entry(client_id).or_default())
        };
        lock.lock_owned().await
    }
}

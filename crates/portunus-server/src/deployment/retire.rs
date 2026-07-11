//! One fail-closed retirement operation shared by all three retirement
//! paths — manual delete, grant-revoke cascade, user-delete cascade
//! (016 FR-002..FR-006, ADR 0003/0004).
//!
//! Shape: the caller commits the durable delete-set in ONE write
//! transaction (rule rows + last-rule `rate_limit_owner` rows, plus the
//! grant/user mutation when the cause is a cascade), producing a
//! [`CommittedRetirementBatch`]. [`execute`] then applies the runtime
//! effects per entry, per-Client ordered: in-memory index removal,
//! aggregate + per-port stats drop, traffic-aggregator baseline clear,
//! owner-cap runtime eviction, and client convergence — a confirmed
//! REMOVE or a disconnect of exactly the delivering session (FR-004).
//! Durable deletion never rolls back on a failed notification.

use std::collections::HashSet;
use std::time::Duration;

use portunus_core::{ClientId, RequestId, RuleId};
use portunus_proto::v1::{
    Protocol as ProtoProto, Rule as ProtoRule, RuleAction, RuleUpdate, ServerMessage,
    server_message,
};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::rules::Rule;
use crate::state::AppState;

/// How long convergence waits for the client's Removed echo before it
/// fails closed by disconnecting the delivering session. Bounded by
/// SC-001's 5-second convergence budget.
pub const REMOVE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// Typed retirement cause, carried into the audit-grade tracing events
/// (Constitution IV) and the convergence task.
#[derive(Debug, Clone)]
pub enum RetireCause {
    Manual,
    GrantRevoked { grant_id: String },
    UserDeleted { user_id: String },
}

impl RetireCause {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::GrantRevoked { .. } => "grant_revoked",
            Self::UserDeleted { .. } => "user_deleted",
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Manual => String::new(),
            Self::GrantRevoked { grant_id } => grant_id.clone(),
            Self::UserDeleted { user_id } => user_id.clone(),
        }
    }
}

/// One rule inside a committed batch. `owner_cap_swept` records that the
/// transaction also deleted the owner's cap row on this rule's client
/// (last-rule sweep, FR-003) so the executor evicts the runtime cache and
/// notifies the client.
#[derive(Debug, Clone)]
pub struct RetirementEntry {
    pub rule: Rule,
    pub owner_cap_swept: bool,
}

/// Durably-committed delete set awaiting runtime effects. Produced inside
/// the caller's single write transaction; consumed exactly once by
/// [`execute`].
#[derive(Debug)]
pub struct CommittedRetirementBatch {
    pub cause: RetireCause,
    pub entries: Vec<RetirementEntry>,
}

/// Compute the `(client, owner)` cap rows that lose their last rule when
/// `doomed` retires: pairs with no surviving rule outside the batch. The
/// caller folds the result into its write transaction.
pub async fn plan_cap_sweeps(state: &AppState, doomed: &[Rule]) -> Vec<(ClientId, String)> {
    let batch_ids: HashSet<RuleId> = doomed.iter().map(|r| r.id).collect();
    let pairs: HashSet<(ClientId, String)> = doomed
        .iter()
        .map(|r| (r.client_id, r.owner_user_id.to_string()))
        .collect();
    let mut sweeps = Vec::new();
    for (client_id, owner) in pairs {
        let survivors = state
            .rules
            .list(Some(&client_id))
            .await
            .into_iter()
            .filter(|r| r.owner_user_id.as_str() == owner && !batch_ids.contains(&r.id))
            .count();
        if survivors == 0 {
            sweeps.push((client_id, owner));
        }
    }
    sweeps
}

/// Assemble batch entries from a delete set + its planned cap sweeps.
#[must_use]
pub fn batch(
    cause: RetireCause,
    doomed: Vec<Rule>,
    sweeps: &[(ClientId, String)],
) -> CommittedRetirementBatch {
    let entries = doomed
        .into_iter()
        .map(|rule| {
            let owner_cap_swept = sweeps
                .iter()
                .any(|(cid, owner)| *cid == rule.client_id && owner == rule.owner_user_id.as_str());
            RetirementEntry {
                rule,
                owner_cap_swept,
            }
        })
        .collect();
    CommittedRetirementBatch { cause, entries }
}

/// Rules owned by `owner` that no remaining grant covers — the cascade
/// delete set (FR-006, outcome parity with the pre-016 cascade: the
/// synthetic User-role identity keeps superadmin-owned rules exempt).
/// Reads the in-memory index UNION the persisted rows so a push racing
/// the cascade cannot slip a just-persisted rule past the recompute pass.
pub async fn uncovered_rules(
    state: &AppState,
    owner: &portunus_auth::UserId,
    remaining: &[portunus_auth::Grant],
) -> Vec<Rule> {
    use crate::operator::rbac;

    let synthetic = portunus_auth::OperatorIdentity {
        user_id: owner.clone(),
        role: portunus_auth::OperatorRole::User,
    };
    let mut by_id: std::collections::HashMap<RuleId, Rule> = state
        .rules
        .list_owned_by(owner)
        .await
        .into_iter()
        .map(|r| (r.id, r))
        .collect();
    if let Ok(persisted) = state.rule_store.list_rules() {
        for rule in persisted {
            if &rule.owner_user_id == owner {
                by_id.entry(rule.id).or_insert(rule);
            }
        }
    }
    by_id
        .into_values()
        .filter(|rule| {
            let push_req = rbac::PushRequest {
                client: &rule.client_name,
                listen_port_start: rule.listen_port,
                listen_port_end: rule.listen_port_end.unwrap_or(rule.listen_port),
                protocol: match rule.protocol {
                    crate::rules::Protocol::Tcp => rbac::PushProtocol::Tcp,
                    crate::rules::Protocol::Udp => rbac::PushProtocol::Udp,
                },
            };
            rbac::enforce_push(&synthetic, &push_req, remaining).is_err()
        })
        .collect()
}

/// Apply the runtime effects of a committed batch. Entries are processed
/// sequentially, so effects for the same Client are ordered; REMOVE frames
/// are enqueued before this function returns, keeping them ahead of any
/// later deployment to the freed ranges on the same control stream
/// (FR-005). Idempotent per entry: an already-gone rule reports
/// `already_retired` and still gets its derived state cleared (FR-016).
pub async fn execute(state: &AppState, batch: CommittedRetirementBatch) {
    for entry in &batch.entries {
        let rule = &entry.rule;
        // 016 US2 (T023): index removal and the REMOVE enqueue happen
        // under the client's deployment lock so a concurrent push or
        // reconnect replay can never slot a frame between them.
        let _deploy_guard = state.deploy_locks.acquire(rule.client_id).await;
        // The manual path claims the in-memory row up front (its 404
        // gate), so a miss here is normal for it; for cascades a miss
        // means the rule was already retired concurrently (FR-016).
        let index_removed = state.rules.remove(rule.id).await.is_ok();
        state
            .stats_cache
            .drop_rule(
                rule.id,
                &rule.client_name,
                rule.owner_user_id.as_str(),
                &state.metrics,
            )
            .await;
        state.per_port_stats.drop_rule(rule.id).await;
        state.traffic_aggregator.drop_rule(rule.id).await;
        if entry.owner_cap_swept {
            // Server-side sweep only — matching the pre-016 gc semantics:
            // no OwnerRateLimitUpdate{REMOVE} goes to the client (FR-015
            // limits the wire deltas to the documented six; the client's
            // in-session envelope simply has no rules left to bind and
            // drops out on its next reconnect via welcome-replay absence).
            state
                .owner_caps
                .evict_cache(&rule.client_id, rule.owner_user_id.as_str())
                .await;
        }
        let delivery = converge_client(state, rule, &batch.cause).await;
        info!(
            event = "deployment.rule_retired",
            cause = batch.cause.kind(),
            cause_detail = %batch.cause.detail(),
            rule_id = %rule.id,
            client_id = %rule.client_id,
            client_name = %rule.client_name,
            owner_user_id = %rule.owner_user_id,
            owner_cap_swept = entry.owner_cap_swept,
            index_removed,
            delivery,
        );
    }
}

/// Converge one online client: enqueue the REMOVE, then confirm the
/// Removed echo within [`REMOVE_CONFIRM_TIMEOUT`] or disconnect exactly
/// the session the frame was sent on. Offline clients need no transport
/// action — replay-on-reconnect only covers surviving rules.
async fn converge_client(state: &AppState, rule: &Rule, cause: &RetireCause) -> &'static str {
    let Some(handle) = state.clients.session_handle(&rule.client_id).await else {
        return "offline";
    };
    let request_id = RequestId::new().to_string();
    let (tx, rx) = oneshot::channel();
    handle
        .status_waiters
        .lock()
        .await
        .insert(request_id.clone(), tx);
    let update = remove_update(rule, &request_id);
    if handle.outbound.send(Ok(update)).await.is_err() {
        handle.status_waiters.lock().await.remove(&request_id);
        state
            .clients
            .disconnect_session(&rule.client_id, handle.session_id)
            .await;
        return "send_failed_disconnected";
    }
    let clients = state.clients.clone();
    let waiters = handle.status_waiters.clone();
    let client_id = rule.client_id;
    let session_id = handle.session_id;
    let rule_id = rule.id;
    let cause_kind = cause.kind();
    tokio::spawn(async move {
        if let Ok(Ok(_echo)) = tokio::time::timeout(REMOVE_CONFIRM_TIMEOUT, rx).await {
            info!(
                event = "deployment.remove_confirmed",
                rule_id = %rule_id,
                client_id = %client_id,
                cause = cause_kind,
            );
        } else {
            waiters.lock().await.remove(&request_id);
            let disconnected = clients.disconnect_session(&client_id, session_id).await;
            warn!(
                event = "deployment.remove_unconfirmed",
                rule_id = %rule_id,
                client_id = %client_id,
                cause = cause_kind,
                session_disconnected = disconnected,
            );
        }
    });
    "sent"
}

/// REMOVE wire shape — byte-identical to the pre-016 manual-delete frame
/// (the receiver only reads `rule_id`; the rest keeps the canonical
/// message shape).
fn remove_update(rule: &Rule, request_id: &str) -> ServerMessage {
    ServerMessage {
        payload: Some(server_message::Payload::RuleUpdate(RuleUpdate {
            request_id: request_id.to_string(),
            action: RuleAction::Remove as i32,
            rule: Some(ProtoRule {
                rule_id: rule.id.0,
                listen_port: u32::from(rule.listen_port),
                target_host: rule.target_host.clone(),
                target_port: u32::from(rule.target_port),
                protocol: ProtoProto::Tcp as i32,
                listen_port_end: rule.listen_port_end.map_or(0, u32::from),
                target_port_end: rule.target_port_end.map_or(0, u32::from),
                prefer_ipv6: rule.prefer_ipv6,
                targets: Vec::new(),
                health_check_interval_secs: 0,
                sni_pattern: None,
                rate_limit: None,
                owner_id: None,
            }),
        })),
    }
}

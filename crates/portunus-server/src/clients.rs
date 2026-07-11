//! In-memory registry of currently-connected clients.
//!
//! See `data-model.md` § `ConnectedClient`. Bounded by ≤100 entries (SC-004a).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use portunus_core::{ClientId, ClientName};
use portunus_proto::v1::{Protocol, RuleStatus as ProtoRuleStatus, ServerMessage};
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio_util::sync::CancellationToken;
use tonic::Status;

/// Channel used by the operator path to push `ServerMessage`s into a connected
/// session's outbound stream.
pub type OutboundSender = tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>;

/// Per-session map of `request_id` → oneshot waiter for the matching client
/// `RuleStatus` echo. Cleared when the session ends (waiters get dropped,
/// callers see `await` return `Err`, which they translate to `ack_timeout`
/// or `client_not_connected` depending on phase).
pub type StatusWaiters = Arc<Mutex<HashMap<String, oneshot::Sender<ProtoRuleStatus>>>>;

#[derive(Debug, Clone)]
pub struct ConnectedClient {
    // The registry is keyed by the stable `ClientId` (015-client-stable-id).
    // `client_name` is the free-form display name carried alongside for
    // snapshot consumers (operator API) and the name-scan bridge methods.
    pub client_name: ClientName,
    pub remote_addr: Option<SocketAddr>,
    pub connected_at: DateTime<Utc>,
    pub cancel_token: CancellationToken,
    pub session_id: u64,
    pub outbound: OutboundSender,
    pub status_waiters: StatusWaiters,
    /// Forwarding protocols this client can activate. Defaults to
    /// `{Protocol::Tcp}` for v0.3.0 clients that never send Hello;
    /// v0.4.0 clients populate this from `Hello.supported_protocols`.
    /// Used by `push-rule` validation to reject UDP rules pre-wire
    /// (HIGH-1 review fix). See `data-model.md` § Capability negotiation.
    pub supported_protocols: HashSet<Protocol>,

    /// Client binary version (007-multi-target-failover, R-007).
    /// Populated from `Hello.client_version` once the service layer has
    /// parsed the first inbound message; `None` for clients that have
    /// not yet sent (or never send) a Hello. Used by the operator HTTP
    /// guard to refuse multi-target push to a `< 0.7.0` client (which
    /// cannot decode `Rule.targets` and would activate a broken
    /// single-target rule with empty `target_host`).
    pub client_version: Option<String>,
}

impl ConnectedClient {
    /// Capability check used by `push-rule` validation. Returns false
    /// for `Protocol::Unspecified` regardless of what the set holds.
    #[must_use]
    pub fn supports(&self, p: Protocol) -> bool {
        if matches!(p, Protocol::Unspecified) {
            return false;
        }
        self.supported_protocols.contains(&p)
    }
}

/// Session-scoped handles for the retirement executor: the outbound
/// channel and waiter map of one specific live session, plus its id so a
/// failed/unconfirmed delivery can disconnect exactly that session.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    pub outbound: OutboundSender,
    pub status_waiters: StatusWaiters,
    pub session_id: u64,
}

#[derive(Debug, Clone)]
pub struct ConnectedClients {
    inner: Arc<RwLock<HashMap<ClientId, ConnectedClient>>>,
    next_session: Arc<AtomicU64>,
    session_root: CancellationToken,
}

impl Default for ConnectedClients {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            next_session: Arc::default(),
            session_root: CancellationToken::new(),
        }
    }
}

#[allow(dead_code)] // `new`, `len`, `is_empty` are exercised by tests and US3 metrics.
impl ConnectedClients {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a freshly-authenticated client, keyed by its stable
    /// `client_id`. If a previous session for the same id is still tracked,
    /// its `cancel_token` is fired so the old stream tears down — only one
    /// live session per client at a time.
    pub async fn register(
        &self,
        client_id: ClientId,
        client_name: ClientName,
        remote_addr: Option<SocketAddr>,
        cancel_token: CancellationToken,
        outbound: OutboundSender,
        status_waiters: StatusWaiters,
    ) -> u64 {
        let session_id = self.next_session.fetch_add(1, Ordering::Relaxed);
        // Default to v0.3.0 capability set (TCP only) until/unless a
        // Hello carrying `supported_protocols` is observed. Service-layer
        // (T008) calls `set_supported_protocols` once it has parsed the
        // first inbound message.
        let mut default_caps = HashSet::new();
        default_caps.insert(Protocol::Tcp);
        let entry = ConnectedClient {
            client_name,
            remote_addr,
            connected_at: Utc::now(),
            cancel_token,
            session_id,
            outbound,
            status_waiters,
            supported_protocols: default_caps,
            client_version: None,
        };
        let mut guard = self.inner.write().await;
        if let Some(prev) = guard.insert(client_id, entry) {
            prev.cancel_token.cancel();
        }
        session_id
    }

    /// Replace the registered client's `supported_protocols` (called by
    /// the service layer once a Hello message has been parsed). The
    /// `session_id` guard mirrors `unregister`: a late-arriving Hello
    /// from a torn-down session must not clobber a freshly reconnected
    /// session's capabilities. Returns true on apply, false if the
    /// client/session pair is no longer current.
    pub async fn set_supported_protocols(
        &self,
        client_id: &ClientId,
        session_id: u64,
        caps: HashSet<Protocol>,
    ) -> bool {
        let mut guard = self.inner.write().await;
        if let Some(existing) = guard.get_mut(client_id)
            && existing.session_id == session_id
        {
            existing.supported_protocols = caps;
            return true;
        }
        false
    }

    /// Capability check used by the operator-side push-rule path. Looks
    /// up the connected client and asks whether it can activate
    /// `protocol`. Returns `None` when the client is not connected.
    pub async fn supports(&self, client_id: &ClientId, protocol: Protocol) -> Option<bool> {
        let guard = self.inner.read().await;
        guard.get(client_id).map(|c| c.supports(protocol))
    }

    /// Replace the registered client's `client_version` (called by the
    /// service layer once it has parsed the first Hello). Mirrors
    /// `set_supported_protocols` semantics — the `session_id` guard
    /// rejects late-arriving Hellos from a torn-down session.
    /// 007-multi-target-failover (R-007).
    pub async fn set_client_version(
        &self,
        client_id: &ClientId,
        session_id: u64,
        version: String,
    ) -> bool {
        let mut guard = self.inner.write().await;
        if let Some(existing) = guard.get_mut(client_id)
            && existing.session_id == session_id
        {
            existing.client_version = Some(version);
            return true;
        }
        false
    }

    /// Snapshot the connected client's last-known `client_version`.
    /// Returns `None` when the client is not connected, OR when the
    /// client has not yet sent a Hello with `client_version`.
    /// 007-multi-target-failover (R-007).
    pub async fn client_version_of(&self, client_id: &ClientId) -> Option<String> {
        let guard = self.inner.read().await;
        guard.get(client_id).and_then(|c| c.client_version.clone())
    }

    /// Snapshot the (outbound, waiters) handles for a connected client, used
    /// by the operator path to push a `RuleUpdate` and await the matching
    /// `RuleStatus`.
    pub async fn handles(&self, client_id: &ClientId) -> Option<(OutboundSender, StatusWaiters)> {
        let guard = self.inner.read().await;
        guard
            .get(client_id)
            .map(|c| (c.outbound.clone(), c.status_waiters.clone()))
    }

    /// Snapshot the outbound/waiter handles PLUS the delivering session id
    /// for a connected client. The retirement executor uses the session id
    /// to fail closed on exactly the session a REMOVE was sent to
    /// (016 FR-004) — never a fresh reconnect that raced in after the send.
    pub async fn session_handle(&self, client_id: &ClientId) -> Option<SessionHandle> {
        let guard = self.inner.read().await;
        guard.get(client_id).map(|c| SessionHandle {
            outbound: c.outbound.clone(),
            status_waiters: c.status_waiters.clone(),
            session_id: c.session_id,
        })
    }

    /// Fire the cancel token of the client's session iff it is still the
    /// exact session identified by `session_id`. A stale id (client
    /// already reconnected) is a no-op — the new session never saw the
    /// unconfirmed frame and gets a correct replay instead.
    pub async fn disconnect_session(&self, client_id: &ClientId, session_id: u64) -> bool {
        let guard = self.inner.read().await;
        if let Some(c) = guard.get(client_id)
            && c.session_id == session_id
        {
            c.cancel_token.cancel();
            return true;
        }
        false
    }

    /// Remove the client iff `session_id` matches the value seen at
    /// `register` time. Guards against a reconnect overwriting our entry
    /// before the previous session's drop runs.
    pub async fn unregister(&self, client_id: &ClientId, session_id: u64) {
        let mut guard = self.inner.write().await;
        if let Some(existing) = guard.get(client_id)
            && existing.session_id == session_id
        {
            guard.remove(client_id);
        }
    }

    /// Fire the connected client's cancel token (if any) — used by the
    /// `revoke` operator action.
    pub async fn disconnect(&self, client_id: &ClientId) -> bool {
        let guard = self.inner.read().await;
        if let Some(c) = guard.get(client_id) {
            c.cancel_token.cancel();
            true
        } else {
            false
        }
    }

    /// Name-scan bridge for operator-side callers that only hold a
    /// `client_name` sourced from a persisted row or a (legacy) name-keyed
    /// URL path. The registry is bounded (≤100 entries, SC-004a) so the
    /// linear scan is cheap. When duplicate display names are connected
    /// (FR-013 now permits this) the first match wins — these push paths
    /// target whichever live session currently holds the name, which
    /// matches the pre-015 single-entry-per-name behaviour. Operator
    /// addressing migrates to `client_id` end-to-end in US3 (T020).
    pub async fn handles_by_name(
        &self,
        client_name: &ClientName,
    ) -> Option<(OutboundSender, StatusWaiters)> {
        let guard = self.inner.read().await;
        guard
            .values()
            .find(|c| &c.client_name == client_name)
            .map(|c| (c.outbound.clone(), c.status_waiters.clone()))
    }

    /// Name-scan bridge returning the stable `client_id` of a connected
    /// client by display name. Used by the operator rule-push path to
    /// stamp the rule with the client's id (rules are keyed by id, T015).
    /// First match wins on duplicate display names — same semantics as
    /// [`Self::handles_by_name`], and the push path already requires the
    /// client to be connected.
    pub async fn client_id_by_name(&self, client_name: &ClientName) -> Option<ClientId> {
        let guard = self.inner.read().await;
        guard
            .iter()
            .find(|(_, c)| &c.client_name == client_name)
            .map(|(id, _)| *id)
    }

    /// Name-scan bridge mirroring [`Self::client_version_of`] for callers
    /// that only hold a `client_name`. See [`Self::handles_by_name`].
    pub async fn client_version_by_name(&self, client_name: &ClientName) -> Option<String> {
        let guard = self.inner.read().await;
        guard
            .values()
            .find(|c| &c.client_name == client_name)
            .and_then(|c| c.client_version.clone())
    }

    /// Name-scan bridge mirroring [`Self::supports`]. See
    /// [`Self::handles_by_name`].
    pub async fn supports_by_name(
        &self,
        client_name: &ClientName,
        protocol: Protocol,
    ) -> Option<bool> {
        let guard = self.inner.read().await;
        guard
            .values()
            .find(|c| &c.client_name == client_name)
            .map(|c| c.supports(protocol))
    }

    /// Name-scan bridge mirroring [`Self::disconnect`]. Fires the cancel
    /// token of every live session whose display name matches (duplicate
    /// names are now permitted, FR-013). Returns true if at least one
    /// session was signalled. See [`Self::handles_by_name`].
    pub async fn disconnect_by_name(&self, client_name: &ClientName) -> bool {
        let guard = self.inner.read().await;
        let mut any = false;
        for c in guard.values().filter(|c| &c.client_name == client_name) {
            c.cancel_token.cancel();
            any = true;
        }
        any
    }

    pub async fn snapshot(&self) -> HashMap<ClientId, ConnectedClient> {
        self.inner.read().await.clone()
    }

    pub async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.inner.read().await.is_empty()
    }

    /// Root token whose `child()` is given to each client session. Cancel
    /// the root to tear down every connected client (server shutdown).
    #[must_use]
    pub fn session_root_token(&self) -> &CancellationToken {
        &self.session_root
    }

    pub fn shutdown(&self) {
        self.session_root.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn make_client() -> ConnectedClient {
        let (tx, _rx) = mpsc::channel(1);
        let mut caps = HashSet::new();
        caps.insert(Protocol::Tcp);
        ConnectedClient {
            client_name: "edge-01".parse().expect("client name"),
            remote_addr: None,
            connected_at: Utc::now(),
            cancel_token: CancellationToken::new(),
            session_id: 0,
            outbound: tx,
            status_waiters: Arc::default(),
            supported_protocols: caps,
            client_version: None,
        }
    }

    #[test]
    fn fresh_connected_client_supports_only_tcp_by_default() {
        let c = make_client();
        assert!(c.supports(Protocol::Tcp));
        assert!(!c.supports(Protocol::Udp));
        // PROTOCOL_UNSPECIFIED is never reported as supported, even if
        // (somehow) inserted into the set — defence-in-depth for
        // `supports()`'s contract.
        assert!(!c.supports(Protocol::Unspecified));
    }

    #[test]
    fn adding_udp_to_capabilities_makes_supports_true() {
        let mut c = make_client();
        c.supported_protocols.insert(Protocol::Udp);
        assert!(c.supports(Protocol::Tcp));
        assert!(c.supports(Protocol::Udp));
    }

    #[test]
    fn supports_unspecified_is_always_false_even_if_in_set() {
        let mut c = make_client();
        c.supported_protocols.insert(Protocol::Unspecified);
        assert!(!c.supports(Protocol::Unspecified));
    }

    #[tokio::test]
    async fn register_defaults_to_tcp_only_until_set_supported_protocols() {
        let registry = ConnectedClients::new();
        let (tx, _rx) = mpsc::channel(1);
        let id = ClientId::new();
        let session_id = registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        assert_eq!(registry.supports(&id, Protocol::Tcp).await, Some(true));
        assert_eq!(registry.supports(&id, Protocol::Udp).await, Some(false));

        let mut caps = HashSet::new();
        caps.insert(Protocol::Tcp);
        caps.insert(Protocol::Udp);
        assert!(
            registry
                .set_supported_protocols(&id, session_id, caps)
                .await
        );

        assert_eq!(registry.supports(&id, Protocol::Tcp).await, Some(true));
        assert_eq!(registry.supports(&id, Protocol::Udp).await, Some(true));
    }

    #[tokio::test]
    async fn set_supported_protocols_rejects_stale_session() {
        let registry = ConnectedClients::new();
        let (tx, _rx) = mpsc::channel(1);
        let id = ClientId::new();
        let _session_id = registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        let mut caps = HashSet::new();
        caps.insert(Protocol::Udp);
        // Session id 99 was never issued — must be rejected so a late
        // Hello from a torn-down session can't clobber a reconnect.
        assert!(!registry.set_supported_protocols(&id, 99, caps).await);
        assert_eq!(registry.supports(&id, Protocol::Udp).await, Some(false));
    }

    #[tokio::test]
    async fn distinct_clients_with_same_display_name_coexist() {
        // FR-013: duplicate display names are allowed. Two distinct ids
        // sharing one client_name must both be tracked (no collision).
        let registry = ConnectedClients::new();
        let (tx_a, _ra) = mpsc::channel(1);
        let (tx_b, _rb) = mpsc::channel(1);
        let id_a = ClientId::new();
        let id_b = ClientId::new();
        let name: ClientName = "Acme Prod".parse().unwrap();
        registry
            .register(
                id_a,
                name.clone(),
                None,
                CancellationToken::new(),
                tx_a,
                Arc::default(),
            )
            .await;
        registry
            .register(
                id_b,
                name.clone(),
                None,
                CancellationToken::new(),
                tx_b,
                Arc::default(),
            )
            .await;
        assert_eq!(registry.len().await, 2, "same name, distinct ids coexist");
        assert!(registry.handles_by_name(&name).await.is_some());
    }

    #[tokio::test]
    async fn re_register_same_id_fires_previous_cancel_token() {
        // Registering a second session for an already-tracked id must fire
        // the previous session's cancel token so the old stream tears down.
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let prev_token = CancellationToken::new();
        let (tx_a, _ra) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                prev_token.clone(),
                tx_a,
                Arc::default(),
            )
            .await;
        assert!(!prev_token.is_cancelled());

        let (tx_b, _rb) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx_b,
                Arc::default(),
            )
            .await;

        assert!(
            prev_token.is_cancelled(),
            "old session's cancel token must fire on re-register"
        );
        assert_eq!(registry.len().await, 1, "only one live session per id");
    }

    #[tokio::test]
    async fn set_client_version_applies_then_rejects_stale_session() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let (tx, _rx) = mpsc::channel(1);
        let session_id = registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        // No Hello observed yet -> version is None.
        assert_eq!(registry.client_version_of(&id).await, None);

        // Matching session id applies the version.
        assert!(
            registry
                .set_client_version(&id, session_id, "0.7.0".to_string())
                .await
        );
        assert_eq!(
            registry.client_version_of(&id).await,
            Some("0.7.0".to_string())
        );

        // A mismatched (stale) session id must be rejected, leaving the
        // previously-applied version untouched.
        assert!(
            !registry
                .set_client_version(&id, session_id + 1, "9.9.9".to_string())
                .await
        );
        assert_eq!(
            registry.client_version_of(&id).await,
            Some("0.7.0".to_string())
        );
    }

    #[tokio::test]
    async fn set_client_version_unknown_id_returns_false() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        assert!(
            !registry
                .set_client_version(&id, 0, "0.7.0".to_string())
                .await
        );
        assert_eq!(registry.client_version_of(&id).await, None);
    }

    #[tokio::test]
    async fn client_version_of_unknown_id_returns_none() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        assert_eq!(registry.client_version_of(&id).await, None);
    }

    #[tokio::test]
    async fn handles_returns_some_for_connected_none_for_unknown() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let unknown = ClientId::new();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        assert!(registry.handles(&id).await.is_some());
        assert!(registry.handles(&unknown).await.is_none());
    }

    #[tokio::test]
    async fn supports_unknown_id_returns_none() {
        let registry = ConnectedClients::new();
        let unknown = ClientId::new();
        assert_eq!(registry.supports(&unknown, Protocol::Tcp).await, None);
    }

    #[tokio::test]
    async fn unregister_removes_on_matching_session_only() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let (tx, _rx) = mpsc::channel(1);
        let session_id = registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        // A non-matching session id must not remove the live entry.
        registry.unregister(&id, session_id + 1).await;
        assert_eq!(registry.len().await, 1);

        // The matching session id removes it.
        registry.unregister(&id, session_id).await;
        assert_eq!(registry.len().await, 0);
        assert!(registry.is_empty().await);
    }

    #[tokio::test]
    async fn unregister_unknown_id_is_noop() {
        let registry = ConnectedClients::new();
        let unknown = ClientId::new();
        // No entry to match — must not panic and must leave the map empty.
        registry.unregister(&unknown, 0).await;
        assert!(registry.is_empty().await);
    }

    #[tokio::test]
    async fn disconnect_fires_cancel_token_for_connected_client() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let token = CancellationToken::new();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                token.clone(),
                tx,
                Arc::default(),
            )
            .await;

        assert!(!token.is_cancelled());
        assert!(registry.disconnect(&id).await);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn disconnect_unknown_id_returns_false() {
        let registry = ConnectedClients::new();
        let unknown = ClientId::new();
        assert!(!registry.disconnect(&unknown).await);
    }

    #[tokio::test]
    async fn client_id_by_name_finds_registered_client() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let name: ClientName = "Acme Prod".parse().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                name.clone(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        assert_eq!(registry.client_id_by_name(&name).await, Some(id));
        let missing: ClientName = "nobody".parse().unwrap();
        assert_eq!(registry.client_id_by_name(&missing).await, None);
    }

    #[tokio::test]
    async fn client_version_by_name_mirrors_client_version_of() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let name: ClientName = "edge-01".parse().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let session_id = registry
            .register(
                id,
                name.clone(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        // Before a Hello: no version even though the name resolves.
        assert_eq!(registry.client_version_by_name(&name).await, None);

        registry
            .set_client_version(&id, session_id, "0.7.0".to_string())
            .await;
        assert_eq!(
            registry.client_version_by_name(&name).await,
            Some("0.7.0".to_string())
        );

        let missing: ClientName = "nobody".parse().unwrap();
        assert_eq!(registry.client_version_by_name(&missing).await, None);
    }

    #[tokio::test]
    async fn supports_by_name_mirrors_supports() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let name: ClientName = "edge-01".parse().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                name.clone(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        assert_eq!(
            registry.supports_by_name(&name, Protocol::Tcp).await,
            Some(true)
        );
        assert_eq!(
            registry.supports_by_name(&name, Protocol::Udp).await,
            Some(false)
        );

        let missing: ClientName = "nobody".parse().unwrap();
        assert_eq!(
            registry.supports_by_name(&missing, Protocol::Tcp).await,
            None
        );
    }

    #[tokio::test]
    async fn disconnect_by_name_fires_every_matching_session() {
        // FR-013: duplicate display names are permitted, so disconnect_by_name
        // must fire the cancel token of every matching live session.
        let registry = ConnectedClients::new();
        let name: ClientName = "Acme Prod".parse().unwrap();
        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        let (tx_a, _ra) = mpsc::channel(1);
        let (tx_b, _rb) = mpsc::channel(1);
        registry
            .register(
                ClientId::new(),
                name.clone(),
                None,
                token_a.clone(),
                tx_a,
                Arc::default(),
            )
            .await;
        registry
            .register(
                ClientId::new(),
                name.clone(),
                None,
                token_b.clone(),
                tx_b,
                Arc::default(),
            )
            .await;

        assert!(registry.disconnect_by_name(&name).await);
        assert!(token_a.is_cancelled());
        assert!(token_b.is_cancelled());
    }

    #[tokio::test]
    async fn disconnect_by_name_unknown_returns_false() {
        let registry = ConnectedClients::new();
        let missing: ClientName = "nobody".parse().unwrap();
        assert!(!registry.disconnect_by_name(&missing).await);
    }

    #[tokio::test]
    async fn snapshot_clones_current_entries() {
        let registry = ConnectedClients::new();
        let id = ClientId::new();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;

        let snap = registry.snapshot().await;
        assert_eq!(snap.len(), 1);
        assert!(snap.contains_key(&id));
        assert_eq!(
            snap.get(&id).unwrap().client_name,
            "edge-01".parse::<ClientName>().unwrap()
        );
    }

    #[tokio::test]
    async fn is_empty_reflects_registry_state() {
        let registry = ConnectedClients::new();
        assert!(registry.is_empty().await);

        let id = ClientId::new();
        let (tx, _rx) = mpsc::channel(1);
        registry
            .register(
                id,
                "edge-01".parse().unwrap(),
                None,
                CancellationToken::new(),
                tx,
                Arc::default(),
            )
            .await;
        assert!(!registry.is_empty().await);
    }

    #[test]
    fn session_root_token_child_is_cancelled_by_shutdown() {
        // session_root_token() hands out the root whose children drive each
        // session; shutdown() cancels the root and therefore the children.
        let registry = ConnectedClients::new();
        let root = registry.session_root_token();
        assert!(!root.is_cancelled());
        let child = root.child_token();
        assert!(!child.is_cancelled());

        registry.shutdown();
        assert!(registry.session_root_token().is_cancelled());
        assert!(child.is_cancelled());
    }
}

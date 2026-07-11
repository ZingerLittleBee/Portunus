# Portunus

Portunus manages forwarding through enrolled edge Clients under operator-controlled authorization and traffic policy.

## Client identity

**Client**:
A reserved or provisioned edge-node identity with one immutable Client Identifier and one mutable Client Name.
_Avoid_: Agent, node

**Client Identifier**:
The stable, opaque identity of a Client. Targeting or authorizing a specific Client always uses this value.
_Avoid_: Client Name, display label

**Client Name**:
A mutable, non-unique, human-readable label for a Client. It never identifies or authorizes a Client.
_Avoid_: Client identity, authorization key

**Awaiting Enrollment Client**:
A reserved Client Identifier and mutable display record whose initial credential has not yet been activated. It is visible to operators but is not a provisioned target for Grants or Rules.
_Avoid_: Active Client, pending Grant target

## Authorization

**Grant**:
One atomically revocable, operator-managed authorization for a User over a listen-port range and protocol set, scoped either to all provisioned Clients or to an explicit set of provisioned Clients.
_Avoid_: Client Grant, role, quota

**Grant Identifier**:
The stable identity of one Grant, retained even when that Grant targets multiple Clients.
_Avoid_: Client Grant Identifier, target identifier

**Unresolved Legacy Grant**:
A migrated name-scoped Grant that matched no Client. It remains visible to superadmins for explicit binding or deletion, but is inactive, never participates in authorization, and never binds automatically to a future Client Name.
_Avoid_: Pending Grant

## Rule deployment

**Rule**:
A desired forwarding configuration identified by one stable Rule Identifier. Its persisted presence means the configuration remains desired independently of any particular Client session or deployment attempt.
_Avoid_: Deployment attempt, listener process

**Deployment Attempt**:
One correlated effort to realize a Rule on a specific Client session. Only the current attempt may update the Rule's observed Pending, Active, or Failed deployment state.
_Avoid_: Rule, retry counter

**Pending Rule**:
A durably desired Rule whose activation outcome has not yet been confirmed by its Client. It remains addressable, is replayed after reconnect or restart, and may later become Active or Failed.
_Avoid_: Queued request, temporary Rule

**Rule Retirement**:
Removal of a desired Rule and convergence of its runtime effects. It completes when persistent and in-memory state are clean and the Client is offline, confirms removal, or has the affected session disconnected.
_Avoid_: Row deletion

**Failed Rule**:
A desired Rule whose latest deployment attempt was explicitly rejected by its Client. It retains its failure reason and identity, is not replayed automatically, and requires explicit retry or retirement.
_Avoid_: Retired Rule, missing Rule

## UDP forwarding

**UDP Flow**:
A mapping from one Rule listen port and client source address to one connected upstream socket. Its selected upstream remains sticky until eviction or Rule shutdown.
_Avoid_: Datagram, TCP connection

**UDP Rule Runtime**:
The sole live owner of one UDP Rule's bound listener sockets, rule-wide flow registry, upstream selection, policy enforcement, observability, and ordered shutdown.
_Avoid_: Per-port flow table, multi-target UDP adapter

## Traffic control

**Traffic Policy**:
The live composition of User and Rule admission limits, directional bandwidth limits, and the User's traffic quota for one Rule. It determines policy outcomes but not protocol-specific socket behavior.
_Avoid_: Grant, forwarding adapter

**Flow Permit**:
An owned permission for one TCP connection or UDP Flow to remain admitted. It holds any User and Rule concurrency reservations until the flow actually ends.
_Avoid_: Grant, connection token

## Operator interface

**Wire Projection**:
A versioned HTTP request, response, query, or error representation derived deliberately from domain state. It is the shared contract for the server, operator CLI, and generated Web UI types.
_Avoid_: Database row, domain model, UI read model

**UI Read Model**:
A Web UI-only composition or presentation model built from generated Wire Projections without redefining or repairing their identity and serialization rules.
_Avoid_: HTTP DTO

## Client provisioning

**Enrollment Invitation**:
A short-lived, one-time authorization to stage either the initial credential for an Awaiting Enrollment Client or a replacement credential for a specific existing Client. It owns a frozen connection profile and an explicit lifecycle state.
_Avoid_: Client credential, bearer token, Client

**Client Credential**:
A bearer credential for exactly one Client and one monotonically increasing Credential Generation. The server persists only its hash. It is Pending, Active, or Revoked.
_Avoid_: Enrollment Invitation, enrollment code

**Pending Credential**:
A redeemed Client Credential that has been delivered to a Client but has not yet authenticated a Control session. It does not replace the current Active credential until activation.
_Avoid_: Active credential, unused Enrollment Invitation

**Credential Generation**:
A monotonically increasing version of a Client's credential authority. The Client roster persists the authority fence, and session registration accepts only the current Active credential after revalidating that fence.
_Avoid_: Session Identifier, token issue timestamp

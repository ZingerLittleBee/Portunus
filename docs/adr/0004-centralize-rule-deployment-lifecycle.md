---
status: accepted
---

# Centralize the Rule deployment lifecycle

One `RuleDeployment` module owns durable staging, canonical Client messages, acknowledgement correlation, reconnect replay, status persistence, explicit retry, and fail-closed retirement for every Rule shape. HTTP and CLI adapters provide validated commands, while the gRPC adapter forwards session-connect and status events; none of those adapters independently change Rule deployment state.

`AccessControl` remains responsible for operator authorization and same-User coordination. It calls `RuleDeployment` to stage authorized Rules and hands it committed retirement batches after combined Grant transactions. `RuleDeployment` does not read or mutate Grants, preventing a circular dependency, and no other module performs Rule runtime effects. The module serializes overlap validation and durable reservation per Client, then retains the existing in-memory overlap index and SQLite persistence as private implementation collaborators rather than introducing repository traits for single implementations.

Durable state changes precede their in-memory projections. A deployment attempt is persisted before its Client message is enqueued, and an accepted status is persisted before memory is updated. Retirement deletes desired state before runtime cleanup and converges an online Client through confirmed removal or exact-session disconnection. These orderings make restart hydration and reconnect replay repair partial runtime work instead of reviving stale or unauthorized Rules.

The module owns five command families: deploy a validated Rule draft, explicitly retry a Failed Rule, reconcile desired Rules for a connected session, apply a correlated Client status, and retire one or more Rules for a typed cause. `AccessControl` invokes deploy and retry, and hands authorization-driven committed batches back for convergence; the gRPC adapter invokes reconcile and status application; manual retirement invokes the same command after its access check. A private committed-retirement batch carries the result of any combined Grant or User transaction into runtime convergence without exposing SQLite transactions to handlers.

Retirement has one effects list regardless of cause: delete persistent desired state and any last-Rule owner-cap state atomically, reject late deployment status, remove the in-memory overlap entry, clear aggregate and per-port statistics, clear the traffic aggregator baseline, send the necessary owner-cap and Rule removal commands, and record the cause and delivery outcome. Traffic quotas and traffic history are billing artifacts and remain. Stats ingestion rejects unknown Rule Identifiers or Client Identifier mismatches so late reports cannot recreate retired cache entries.

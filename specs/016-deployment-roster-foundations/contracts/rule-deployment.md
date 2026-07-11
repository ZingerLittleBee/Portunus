# Contract: RuleDeployment module commands

The `deployment` module is the only code allowed to mutate rule lifecycle
state or produce rule runtime effects. Adapters (HTTP, CLI, gRPC service)
validate/translate and call these commands; they never touch `rule_store`,
the overlap index, stats caches, or client sessions for rule purposes.

## deploy(draft, session) → DeployOutcome

- Serialized per Client for overlap-check + durable reservation.
- Persists the rule as Pending **with a fresh `current_attempt_id`** before
  the client message is enqueued.
- Send failure ⇒ rule stays Pending (delta #4); ack timeout ⇒ stays Pending;
  explicit failure ack ⇒ Failed with structured reason, range stays reserved.

## reconcile(session) — reconnect replay

- Replays Active **and Pending** rules (delta #3), each under a fresh
  persisted attempt id; Failed rules are not replayed.
- Ordered after any in-flight retirement convergence for the same Client.

## apply_status(rule_id, client_id, request_id, status)

- Applied iff all three match the current attempt (delta #2); otherwise
  ignored with bounded tracing. Persist before in-memory projection.

## retire(batch: CommittedRetirementBatch)

- Input is produced inside the caller's single write transaction (grant
  change / user delete / manual delete + owner-cap rows, atomically).
- Effects per data-model.md, per-Client ordered, idempotent (FR-016).
- Online client: confirmed REMOVE or exact-session disconnect (delta #1);
  durable deletion never rolls back. Offline client: no transport action.

## ingest_stats(report) — gate (delta #5)

- Rejects unknown `rule_id` or mismatched `client_id` before any aggregator
  or cache write; bounded tracing only (no audit-ring writes — preserves the
  data-plane-events invariant).

## Interim enrollment (FR-017, enrollment_store)

- Redeem/rotate mints generation `clients.next_generation` directly Active,
  revokes the prior Active credential in the same transaction, increments the
  counter, advances `authority_fence`, and keeps today's immediate-disconnect
  behavior. Nothing writes `pending` in this slice.

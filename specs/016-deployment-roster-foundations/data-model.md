# Data Model: Deployment & Roster Foundations

## clients (NEW, V014)

| Field | Type | Notes |
|---|---|---|
| client_id | TEXT PK | ULID, immutable |
| client_name | TEXT NOT NULL | display-only, non-unique |
| client_address | TEXT | mutable display/ops field |
| status | TEXT CHECK IN ('awaiting_enrollment','active','revoked') | lifecycle |
| next_generation | INTEGER NOT NULL | monotone counter; next credential generation to mint |
| authority_fence | INTEGER NOT NULL | highest generation allowed to hold a session |
| created_at / updated_at | TEXT | RFC 3339 |

Backfill: one row per `client_tokens` row; `status = revoked_at IS NULL ?
'active' : 'revoked'`; `next_generation = 2`; `authority_fence = 1`.
`awaiting_enrollment` is unreachable in this slice (staged enrollment lands
later); the CHECK admits it so V-next needs no schema change.

State transitions (this slice): `active ⇄ revoked` only, via existing revoke /
rotation flows. Permanent deletion removes the row (billing tables keep their
`client_id` copies — historical, never re-rostered).

## client_credentials (NEW, V014)

| Field | Type | Notes |
|---|---|---|
| credential_id | TEXT PK | ULID |
| client_id | TEXT NOT NULL REFERENCES clients(client_id) | |
| generation | INTEGER NOT NULL | UNIQUE(client_id, generation) |
| token_hash | TEXT NOT NULL | hash only, never the bearer |
| state | TEXT CHECK IN ('pending','active','revoked') | |
| issued_at / revoked_at | TEXT | |

Invariants: at most one `active` and at most one `pending` per client
(partial unique indexes). This slice writes only `active`/`revoked`
(FR-017); `pending` is admitted by the schema, written by nothing.
Backfill: one generation-1 row per `client_tokens` row, state mirrors the
roster status. `client_tokens` is dropped in V015 after code cutover.
Grant/identity references MUST target `clients`, never this table (FR-014).

## rules (MODIFIED, additive)

New column: `current_attempt_id TEXT NULL` — the correlation id of the one
in-flight deployment attempt (mirrors the wire `request_id`). Persisted
*before* the client message is enqueued (initial push and reconnect replay
alike). `state_kind` CHECK narrows to `('pending','active','failed')`; legacy
`removed` rows are deleted during the same migration.

Status application fence: a `RuleStatus` mutates state only if
`(rule_id, client_id, request_id) == (row.rule_id, row.client_id,
row.current_attempt_id)`. Superseded/unknown → ignored (bounded tracing).

State transitions:

```
(push)    → pending --ack ok--> active
pending --ack fail--> failed          (structured reason; range stays reserved)
pending --timeout/send-fail--> pending  (durable intent; replayed on reconnect)
active/pending --reconnect--> pending under a fresh persisted attempt
any --retire(cause)--> row deleted     (hard delete; fail-closed convergence)
failed --(explicit retry: later slice)
```

## CommittedRetirementBatch (in-memory, NEW)

Produced inside the single write transaction that commits a grant change,
user deletion, or manual delete; consumed by `RuleDeployment` after commit.

| Field | Notes |
|---|---|
| cause | typed: `Manual`, `GrantChange{grant_id}`, `UserDeleted{user_id}` |
| entries | per rule: rule_id, client_id, listen spec, owner_id, was-last-owner-rule flag |

Runtime effects per entry (post-commit, per-Client ordered): reject late
status (attempt cleared with the row), remove overlap entry, drop aggregate +
per-port stats, clear traffic-aggregator baseline, evict the owner-cap
runtime cache (server-side only — no `OwnerRateLimitUpdate{REMOVE}` goes to
the client this slice, preserving the pre-016 gc wire behavior per FR-015's
six-delta bound), send the REMOVE command; on failed confirmed delivery to
an online client → disconnect exactly that session. Idempotent: an entry whose rule is already gone reports
already-retired. Owner-cap persistent state (`rate_limit_owner`) is deleted
inside the same transaction as the rules (ADR 0004 / FR-003).

## Unchanged this slice

`grants` (still name-scoped — migrates in the AccessControl slice),
`client_enrollments` (interim flow re-pointed to mint Active generations,
schema unchanged), `traffic_quotas`, `traffic_samples_1m/1h`,
`rate_limit_owner` (deletion timing changes, schema does not), edge protobuf.

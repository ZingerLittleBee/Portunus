# Research: Deployment & Roster Foundations

All unknowns were resolved by code inspection during the two design reviews of
2026-07-11 (four fact-check passes + one feasibility pass, file:line-grounded).
No NEEDS CLARIFICATION markers remain.

## R-001 — Deployment-attempt correlation without a wire change

**Decision**: Reuse the existing `RuleStatus.request_id` echo as the attempt
correlation token. Persist the current attempt id on the rule row (new
additive column) *before* the client message is sent; apply a status update
only when `rule_id` + `client_id` + `request_id` all match the current attempt.

**Rationale**: Verified in code: the client stores each inbound
`RuleUpdate.request_id` and echoes it in every *unsolicited* `RuleStatus`
(`portunus-client/src/control.rs:1041-1093`, set at `:489/:811/:876`; proto
field `RuleStatus.request_id`, `proto/portunus.proto:342`). The server today
ignores it in `apply_unsolicited_rule_status` (`grpc/service.rs:814-869`) and
persists no attempt id — both are server-side-only additions. ADR 0003's
"no edge protocol change" claim holds.

**Alternatives considered**: New proto attempt field (rejected: wire change
for no gain); in-memory-only attempt map (rejected: restart would drop the
fence exactly when hydration replays make stale status most likely).

## R-002 — Attempt storage shape

**Decision**: One `current_attempt_id TEXT` column on `rules` (additive
migration), not a separate attempts-history table. Replay and retry mint a
fresh ULID, upsert it, then send. Reconnect replay must persist the minted id
(today's `format!("replay-{}", Ulid::new())` at `grpc/service.rs:605` is
send-time-only and unpersisted).

**Rationale**: ADR 0003 requires exactly one *current* attempt per rule;
superseded attempts need only be rejectable, not queryable. Audit trail
already exists via tracing. A history table is speculative generality.

**Alternatives considered**: `deployment_attempts` table (rejected: no reader;
retirement would need cascade cleanup for zero benefit).

## R-003 — Roster/credential split migration strategy

**Decision**: Two-step, mirroring the V011/V012 convention: **V014** creates
`clients` and `client_credentials`, backfills both from `client_tokens`
(status Active/Revoked derived from `revoked_at`; one generation-1 credential
per client; generation counter = 2, fence = 1), and keeps `client_tokens` in
place; Rust readers/writers cut over in the same slice; **V015** drops
`client_tokens` once nothing references it.

**Rationale**: Verified: `client_tokens` has **no inbound foreign keys** and
no triggers (V011 header states it; `grep 'REFERENCES client_tokens'` is
empty), so the split is pure DDL + copy. Refinery's transactional version
gate makes each step idempotent and crash-safe (`store/mod.rs:185-188`).
Two steps keep the working tree runnable between SQL and code changes.

**Alternatives considered**: Single destructive migration (rejected: breaks
the tree mid-slice, violates the repo's established two-step convention);
view-based compatibility shim (rejected: nothing external reads the table).

## R-004 — Single-transaction grant cascade

**Decision**: Compute the delete-set and commit grant mutation + rule
deletions in one `with_write_tx` (`BEGIN IMMEDIATE`), returning a
`CommittedRetirementBatch` for post-commit runtime convergence.

**Rationale**: Verified: all stores wrap one `Arc<Store>` over one r2d2 pool
(`rule_store.rs:14-22`, `operator_store.rs:33-34`, `token_store.rs:24-38`),
and `Store::with_write_tx` (`store/mod.rs:231-242`) can touch `grants` and
`rules` on one connection. Today `delete_grant` commits first and the cascade
runs after, per-rule, best-effort (`operator/grants.rs:196-228`) — the
re-evaluation must move *before* the transaction (compute delete-set), with
the in-memory registry and client convergence staying post-commit (durable
state precedes memory, ADR 0004).

**Alternatives considered**: Two-phase with tombstones (rejected: refinery +
single-writer SQLite already give atomicity; tombstones add states the domain
does not need).

## R-005 — Cascade authorization semantics in this slice

**Decision**: Preserve today's cascade *outcome* (retire exactly the rules no
longer covered by any remaining grant of the owning user, no role bypass).
The existing synthetic-identity workaround (`grants.rs:203-209`) may be kept
internally until the AccessControl slice replaces it; FR-006 constrains the
outcome, not the mechanism.

**Rationale**: Second-review finding S2 — mechanism replacement belongs to
roadmap step 3 (ADR 0002); pulling it forward would change which rules
survive for operator-owned rules, an undocumented delta.

## R-006 — Interim enrollment on the new schema (FR-017)

**Decision**: Legacy redeem/rotation writes the next generation directly as
Active: insert `client_credentials` row (generation = counter), revoke the
previous Active credential in the same transaction, advance the counter and
fence, keep the immediate-disconnect behavior. Pending state is written by
nothing until the staged-enrollment slice.

**Rationale**: Preserves today's observable break-at-redeem semantics
(`enrollment_store.rs:203-215/:260-272`, disconnect at
`grpc/enrollment.rs:75-82`) while exercising the generation/fence machinery
so slice 4 changes policy, not plumbing. Redemption of a deleted client's id
re-materializing the client is retained in this slice (behavior-preserving)
and is removed in the staged-enrollment slice per the approved decision.

**Alternatives considered**: Pending-then-instant-promote (rejected: fakes a
two-phase flow that does not exist yet, and a crash between the two steps
would strand an unpromotable Pending — the exact lock-out ADR 0008 targets).

## R-007 — Characterization harness

**Decision**: Two tiers. (a) Existing `portunus-e2e` binary harness (real
server + client processes, loopback) pins the three retirement paths and
cascade convergence. (b) A new in-process test control client — real tonic
channel, real `portunus.proto`, rustls with pinned cert, loopback — drives
timing-sensitive scenarios: status delay/reorder, stale-attempt injection,
send-failure (close the control stream server-observably, then push). Lives
in `crates/portunus-server/tests/common/control_client.rs`.

**Rationale**: Verified: no in-process gRPC control client exists today; the
`apply_unsolicited_rule_status` unit tests are function-level and would count
as the mocks FR-001 forbids. A crafted protocol peer over a real socket
satisfies Constitution III. "Provably never left the server" is constructed
deterministically by closing the client's control stream before the push —
the outbound `send` then errors without any fault-injection hook.

**Alternatives considered**: Extending the e2e binary harness with timing
control (rejected: black-box processes cannot reorder individual status
frames); tokio-test mocked streams (rejected: violates FR-001/Constitution III).

## R-008 — Stats-ingestion gate

**Decision**: Gate `StatsReport` handling on rule existence + client-id match
before touching `traffic_aggregator`/`stats_cache`; rejected reports emit a
bounded tracing event only (no audit-ring write, consistent with the
data-plane-events invariant).

**Rationale**: Verified today's path records unconditionally with an
`"_unknown"` owner fallback (`grpc/service.rs:339-418`) — the source of
recreated entries after retirement. This is delta #5 of FR-015.

## R-009 — `removed` state retirement

**Decision**: Drop `removed` from the `RuleState` enum and the `state_kind`
CHECK constraint (fold into the attempt-column migration); hydration treats a
legacy `removed` row as deletable residue.

**Rationale**: Verified dead: no production write path produces it
(`rules.rs:1532-1535`); ADR 0003 (amended) mandates hard delete.

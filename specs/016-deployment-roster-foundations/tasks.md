# Tasks: Deployment & Roster Foundations

**Input**: Design documents from `/specs/016-deployment-roster-foundations/`
**Prerequisites**: plan.md, spec.md, research.md, data-model.md, contracts/

**Tests**: Included — Constitution III (test-first) is non-negotiable and the
spec's US4/FR-001 mandates the characterization suite before ownership moves.

**Organization**: Grouped by user story. Execution order deviates from
priority order for a process reason: US4 (characterization) MUST land first
(roadmap step 1 — pin behavior before moving ownership). See Dependencies.

## Format: `[ID] [P?] [Story] Description`

## Phase 1: Setup (test infrastructure scaffolding)

- [X] T001 [P] Create test-support module `crates/portunus-server/tests/common/mod.rs` with a fixture builder that produces a pre-upgrade `state.db` (active + revoked clients, duplicate display names, billing-only client ids in `traffic_samples_*`)
- [X] T002 [P] Scaffold the in-process gRPC test control client in `crates/portunus-server/tests/common/control_client.rs`: real tonic channel over loopback TLS with pinned cert, Hello/Welcome handshake, receive `RuleUpdate`, send `RuleStatus`

## Phase 2: Foundational (blocking prerequisites)

- [X] T003 Finish the test control client in `crates/portunus-server/tests/common/control_client.rs`: craft `RuleStatus` with arbitrary `request_id`, helpers for delayed/reordered status delivery, deterministic control-stream close (for the send-failure scenario, research.md R-007)
- [X] T004 [P] In-process server harness in `crates/portunus-server/tests/common/mod.rs`: boot the gRPC + operator listeners on loopback with a temp data dir, returning operator HTTP handle + enrollment helpers

**Checkpoint**: harness can enroll a test client, push a rule via `/v1`, and observe/craft status frames.

## Phase 3: User Story 4 — Pinned behavioral baseline (P4 — EXECUTES FIRST)

**Goal**: Characterization tests pin today's observable behavior in the four areas; intended deltas are later flipped by explicit test updates in the same change as each delta (SC-006).

**Independent test**: suite passes against the unmodified codebase; altering any pinned behavior fails it.

- [X] T005 [P] [US4] `crates/portunus-server/tests/characterization_retirement.rs`: pin all three retirement paths as they are today — manual delete does full cleanup and returns 404/exit-8 for absent rules; grant-revoke and user-delete cascades delete store+memory only (no client notify, no stats/owner-cap cleanup) — mark the pinned gaps with `// DELTA(1|6)` comments
- [X] T006 [P] [US4] `crates/portunus-server/tests/characterization_status.rs`: pin today's status handling — unsolicited status matched by `rule_id`+`client_id` only (stale ack applied — `DELTA(2)`), Active-only reconnect replay (`DELTA(3)`), delete-on-send-failure (`DELTA(4)`), ack-timeout keeps Pending (stays pinned, no delta)
- [X] T007 [P] [US4] `crates/portunus-server/tests/characterization_grants.rs`: pin grant-race and cascade outcomes — which rules survive a revoke for User- and superadmin-owned rules (synthetic-identity outcome), non-atomic commit window tolerated as pinned behavior
- [X] T008 [P] [US4] `crates/portunus-server/tests/characterization_enrollment.rs`: pin redeem/rotation recovery — break-at-redeem token overwrite + immediate disconnect, response-loss recovery via reissue, deleted-id re-materialization (stays pinned this slice per research.md R-006)
- [X] T009 [US4] `crates/portunus-e2e/tests/`: process-level pin — grant revoke leaves the client forwarding today (`DELTA(1)` marker), manual delete stops it; reuse existing spawn_server/spawn_client harness

**Checkpoint**: `cargo test -p portunus-server --tests` + `cargo test -p portunus-e2e` green on unmodified production code. Commit before any production change.

## Phase 4: User Story 1 — Revoking access always stops forwarding (P1 — MVP)

**Goal**: one fail-closed retirement operation for all three paths; single-transaction cascade; client convergence.

**Independent test**: acceptance scenarios US1 AS1–AS5; SC-001/SC-002 via T016–T017.

- [X] T010 [US1] Create the `deployment` module skeleton: `crates/portunus-server/src/deployment/mod.rs` (command surface per contracts/rule-deployment.md) and `deployment/retire.rs` with `RetireCause` + `CommittedRetirementBatch` types (data-model.md); register in `crates/portunus-server/src/lib.rs` and server state
- [X] T011 [US1] Single-transaction delete-set commit in `crates/portunus-server/src/store/operator_store.rs` + `store/rule_store.rs`: compute newly-unauthorized rules before the tx, commit grant mutation + rule rows + `rate_limit_owner` last-rule rows in one `with_write_tx`, return the batch (research.md R-004; outcome parity per FR-006 — keep the synthetic-identity mechanism internally)
- [X] T012 [US1] Retirement effects executor in `crates/portunus-server/src/deployment/retire.rs` + `clients.rs`: per-client ordered convergence — reject late status, remove overlap entry, drop aggregate/per-port stats, clear traffic-aggregator baseline, owner-cap runtime update, send REMOVE, confirm-or-exact-session-disconnect; idempotent already-retired outcome (FR-016); record typed cause + delivery outcome as audit-grade tracing (ADR 0004, Constitution IV)
- [X] T013 [US1] Rewire manual delete in `crates/portunus-server/src/operator/cli.rs` (`remove_rule`) onto `deployment::retire`, preserving the 404/exit-8 contract (contracts/operator-v1-invariance.md)
- [X] T014 [US1] Rewire grant-revoke cascade in `crates/portunus-server/src/operator/grants.rs` onto delete-set + single tx + batch handoff
- [X] T015 [US1] Rewire user-delete cascade in `crates/portunus-server/src/operator/users.rs` onto the same path
- [X] T016 [US1] Flip characterization test-first: rewrite the `DELTA(1)`/`DELTA(6)` pins in `characterization_retirement.rs` + `characterization_grants.rs` to the new contract and see them fail (red) BEFORE landing T012–T015 in the same change (Constitution III); add three-path parity assertions (SC-002)
- [X] T017 [US1] e2e delta test in `crates/portunus-e2e/tests/`: revoke grant → connected client stops accepting on the range ≤5 s (SC-001); restart-between-commit-and-convergence hydration case; offline client's rules retired while disconnected receive no stale rules on later reconnect (US1 AS3)

**Checkpoint**: US1 deliverable alone = the authorization-leak fix. MVP = Phases 1–4.

## Phase 5: User Story 2 — Deployment status can be trusted (P2)

**Goal**: persisted attempt correlation, fencing, Pending replay, send-fail retention, overlap serialization, stats gate.

**Independent test**: acceptance scenarios US2 AS1–AS5; SC-003 via T025.

- [X] T018 [US2] Additive migration (next free refinery version at land time; V016 if roster lands first): `rules.current_attempt_id TEXT NULL`, narrow `state_kind` CHECK to pending/active/failed, purge legacy `removed` rows; read/write in `crates/portunus-server/src/store/rule_store.rs` (research.md R-002/R-009)
- [X] T019 [US2] Attempt minting in `crates/portunus-server/src/deployment/attempt.rs` + push paths in `operator/cli.rs`: persist fresh attempt id before enqueueing the client message (single- and multi-target push)
- [X] T020 [US2] Status fencing in `crates/portunus-server/src/grpc/service.rs` (`apply_unsolicited_rule_status` + waiter path): apply only on `rule_id`+`client_id`+`request_id` match with the persisted attempt; bounded tracing on rejection
- [X] T021 [US2] Reconnect replay in `crates/portunus-server/src/grpc/service.rs` (`replay_rules_for_client`): include Pending rules, persist the minted attempt id before send (replaces the unpersisted `replay-` ULID)
- [X] T022 [US2] Remove delete-on-send-failure in `crates/portunus-server/src/operator/cli.rs` (both push paths): rule stays Pending on send error
- [X] T023 [US2] Per-client overlap serialization: move overlap-check + durable reservation behind a per-client guard in `crates/portunus-server/src/deployment/mod.rs` (seam at `rules.rs` `push_range`)
- [X] T024 [US2] Stats-ingestion gate in `crates/portunus-server/src/grpc/service.rs` (StatsReport path): reject unknown rule id / client mismatch before aggregator or cache writes; no `_unknown`-owner fallback series (delta 5)
- [X] T025 [US2] Flip characterization test-first: rewrite the `DELTA(2)`/`DELTA(3)`/`DELTA(4)` pins in `characterization_status.rs` to the new contract and see them fail (red) BEFORE landing T020–T022 in the same change (Constitution III); add randomized delay/reorder race suite via the control client (SC-003); concurrent overlapping-push race test (US2 AS4, exercises T023); stats-gate delta test for T024

**Checkpoint**: status integrity deliverable; `/v1` suite untouched except delta tests.

## Phase 6: User Story 3 — Roster/credential split upgrade (P3)

**Goal**: V014/V015 schema split + backfill; interim enrollment on the new schema (FR-017).

**Independent test**: acceptance scenarios US3 AS1–AS4; SC-004 via T030.

- [X] T026 [US3] V014 migration `crates/portunus-server/src/store/migrations/V014__roster_credentials_split.sql` per contracts/migration-roster-split.md (create `clients` + `client_credentials`, partial unique indexes, backfill, keep `client_tokens`)
- [X] T027 [US3] New `crates/portunus-server/src/store/client_store.rs`: roster + credential access; rewire bearer authentication reads onto `client_credentials` (hash-only, unchanged externally)
- [X] T028 [US3] FR-017 interim flow in `crates/portunus-server/src/store/enrollment_store.rs` + `grpc/enrollment.rs`: redeem/rotation mints next generation directly Active, revokes prior Active in the same tx, advances counter + fence, keeps immediate-disconnect (research.md R-006)
- [X] T029 [US3] Cut over remaining `client_tokens` readers/writers (grep-verified sweep incl. Makefile/scripts), then V015 migration `store/migrations/V015__drop_client_tokens.sql`
- [X] T030 [US3] Migration tests in `crates/portunus-server/tests/migration_roster.rs` on the T001 fixture: idempotency (run twice), interrupted-migration restart, auth round-trip before/between/after V014–V015 (SC-004); assert no reference targets `client_credentials` (FR-014) and billing-only client ids gain no roster row; confirm `characterization_enrollment.rs` still passes unmodified (behavior-preserving)

**Checkpoint**: schema foundation ready for the staged-enrollment slice.

## Phase 7: Polish & cross-cutting

- [ ] T031 [P] Full gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo bench -p portunus-forwarder --bench data_plane` ≤5% (SC-007)
- [ ] T032 [P] CHANGELOG.md entry enumerating the six deltas (constitution audit-log rule); sweep `docs/content/docs/` for statements contradicted by deltas 1/3/4
- [ ] T033 Delta-pairing audit: verify each of the six deltas landed with its characterization update in the same commit (`git log -- crates/portunus-server/tests/`), and the pre-existing operator suite is otherwise unmodified (SC-005, SC-006)

## Dependencies

- Phase 1 → Phase 2 → Phase 3 (US4) strictly first: no production change before the US4 checkpoint commit.
- US1 (Phase 4) after US4. US2 (Phase 5) after US1's T010 (deployment module) — T018 is independent of US1 and may start in parallel with Phase 4.
- US3 (Phase 6) after US4 only — independent of US1/US2 (different files except `grpc/enrollment.rs`); may run in parallel with Phase 5.
- Migration version numbers are assigned in land order: V014/V015 belong to US3 per the contract; US2's attempt migration takes the next free version at its land time.
- Phase 7 last.

## Parallel execution examples

- Phase 3: T005, T006, T007, T008 in parallel (four separate test files).
- After US1: T018 (US2 migration) ∥ T026 (US3 V014) ∥ T024 (stats gate) — disjoint files.
- Phase 7: T031 ∥ T032.

## Implementation strategy

MVP = Phases 1–4 (harness + baseline + the authorization-leak fix). Each
phase checkpoint is an independently reviewable commit per the repo's
commit-per-feature convention; US2 and US3 can then proceed in parallel
tracks and Phase 7 closes the slice.

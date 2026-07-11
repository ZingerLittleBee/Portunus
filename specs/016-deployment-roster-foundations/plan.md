# Implementation Plan: Deployment & Roster Foundations

**Branch**: `016-deployment-roster-foundations` | **Date**: 2026-07-11 | **Spec**: [spec.md](spec.md)
**Input**: Feature specification from `/specs/016-deployment-roster-foundations/spec.md`

## Summary

Slice 1 of the architecture program (roadmap steps 1–2): pin current behavior
with a characterization suite, split the client roster from client credentials
in SQLite (ADR 0008 schema prerequisite), and introduce the `RuleDeployment`
retirement core (ADR 0003/0004) — one fail-closed retirement operation shared
by manual delete, grant-revoke cascade, and user-delete cascade, plus persisted
deployment-attempt correlation, Pending replay on reconnect, and per-Client
overlap serialization. The `/v1` operator surface and the edge protobuf stay
unchanged except for the six behavior deltas enumerated in spec FR-015.

Every load-bearing feasibility question was code-verified during the two
design reviews of 2026-07-11 (see research.md): the client already echoes
`request_id` in unsolicited `RuleStatus`, `client_tokens` has no inbound
foreign keys, and all stores share one `Arc<Store>`/pool so the single-
transaction cascade is structurally available.

## Technical Context

**Language/Version**: Rust, edition 2024, MSRV 1.88 (workspace-pinned)
**Primary Dependencies**: tokio, tonic/prost (control plane), axum (operator HTTP), rusqlite + r2d2 + refinery (persistence), ulid. **No new external dependencies.**
**Storage**: Bundled SQLite `<data-dir>/state.db` (WAL, `BEGIN IMMEDIATE` writers); new refinery migrations V014 (additive roster/credential split + backfill) and V015 (drop `client_tokens` after code cutover), plus an additive rule-attempt column
**Testing**: `cargo test` (workspace); new characterization suite = in-crate integration tests (`crates/portunus-server/tests/`) + a purpose-built in-process gRPC test control client speaking `portunus.proto` over loopback TLS; existing `portunus-e2e` binary harness for process-level convergence scenarios
**Target Platform**: Linux server (primary), macOS development
**Project Type**: Rust workspace — this slice touches `portunus-server` only (operator, grpc, store, rules modules); no `portunus-forwarder`/data-plane change
**Performance Goals**: No data-plane hot-path change; control-plane additions (attempt compare, stats-ingestion gate) are O(1) map lookups. Standard bench gate still runs (Constitution II, ≤5%)
**Constraints**: `/v1` operator surface frozen except the six FR-015 deltas; edge protobuf unchanged (FR/ADR-verified: `RuleStatus.request_id` already round-trips); migrations idempotent + crash-safe under refinery's transactional version gate
**Scale/Scope**: ~6 modules in `portunus-server` rewired onto the new `deployment` module; 2 schema migrations; 4 characterization areas; no UI/CLI surface change

## Constitution Check

*GATE: evaluated pre-Phase-0 and re-checked post-Phase-1 — PASS (no violations; Complexity Tracking empty).*

- **I. Security by Default — PASS.** Credential split preserves hash-only
  storage; generations/fences add revocation ordering without new secret
  surfaces; interim redeem keeps break-at-redeem semantics (FR-017). Touches
  credential/token handling ⇒ second reviewer with security context required
  at merge (workflow gate, noted for the PR).
- **II. Performance Is a Feature — PASS.** No hot-path edits; the touched
  paths are control-plane. Bench gate (`cargo bench -p portunus-forwarder`)
  still enforced; SC-007 pins the ≤5% threshold.
- **III. Test-First Discipline — PASS.** Characterization tests land before
  ownership moves (US4, roadmap step 1). The in-process test control client
  drives real sockets over loopback — it is a real protocol peer, not a mock,
  satisfying the contract/integration requirement. Delta tests are updated in
  the same change as each delta (SC-006).
- **IV. Observability & Operability — PASS.** Retirement records typed cause
  + delivery outcome; attempt ids strengthen control→data correlation; no
  logging of secrets.
- **V. Multi-Tenant Isolation — PASS.** Cascade outcome parity (FR-006) keeps
  (tenant, resource) authorization semantics; per-Client serialization narrows
  race windows between tenants' pushes.

## Project Structure

### Documentation (this feature)

```text
specs/016-deployment-roster-foundations/
├── plan.md              # This file
├── research.md          # Phase 0 output
├── data-model.md        # Phase 1 output
├── quickstart.md        # Phase 1 output
├── contracts/
│   ├── migration-roster-split.md   # V014/V015 schema + backfill contract
│   ├── rule-deployment.md          # RuleDeployment module command contract
│   └── operator-v1-invariance.md   # /v1 freeze + the six permitted deltas
└── tasks.md             # Phase 2 output (/speckit-tasks — not created here)
```

### Source Code (repository root)

```text
crates/portunus-server/src/
├── deployment/                  # NEW: RuleDeployment module (ADR 0003/0004)
│   ├── mod.rs                   #   command surface: deploy/reconcile/apply_status/retire
│   ├── retire.rs                #   fail-closed retirement effects list + typed cause
│   └── attempt.rs               #   attempt minting, persistence, status fencing
├── operator/
│   ├── cli.rs                   # push/remove rewired onto deployment::*
│   ├── grants.rs                # cascade → single-tx delete-set + CommittedRetirementBatch
│   ├── users.rs                 # user-delete cascade → same batch path
│   └── http.rs                  # handlers unchanged in shape; call sites rewired
├── grpc/service.rs              # status fencing, Pending replay, stats-ingestion gate
├── rules.rs                     # RuleState keeps Pending/Active/Failed; drop dead 'removed'
├── clients.rs                   # ConnectedClients: exact-session disconnect helper
└── store/
    ├── migrations/V014__roster_credentials_split.sql   # NEW (additive + backfill)
    ├── migrations/V015__drop_client_tokens.sql         # NEW (post-cutover drop)
    ├── client_store.rs          # NEW: clients + client_credentials access
    ├── rule_store.rs            # attempt column read/write
    └── enrollment_store.rs      # interim redeem mints next Active generation (FR-017)

crates/portunus-server/tests/
├── characterization_retirement.rs   # three retirement paths, parity assertions
├── characterization_status.rs       # attempt fencing, replay, race/reorder
├── characterization_grants.rs       # grant-race + cascade outcomes
├── characterization_enrollment.rs   # redeem/rotation recovery on new schema
└── common/control_client.rs         # in-process gRPC test control client (real proto, loopback TLS)

crates/portunus-e2e/tests/           # process-level convergence pins (existing harness)
```

**Structure Decision**: All changes live in `portunus-server` (plus its tests).
The new `deployment` module is the single owner of rule lifecycle effects;
`operator/*` and `grpc/service.rs` become adapters, matching ADR 0004's
boundary. Store gains one new access module and two migrations following the
V011/V012 two-step convention (additive first, destructive after cutover).

## Complexity Tracking

*No constitution violations — table intentionally empty.*

# Feature Specification: Deployment & Roster Foundations

**Feature Branch**: `016-deployment-roster-foundations`
**Created**: 2026-07-11
**Status**: Draft
**Input**: User description: "Architecture program slice 1 — foundations: characterization tests that pin current behavior; split the client roster from client credentials with backfill; introduce the RuleDeployment retirement core (one fail-closed retirement operation for all paths, per-Client overlap serialization, committed-retirement batches, attempt correlation, reconnect replay of Pending rules) while preserving the existing /v1 operator surface. Design authority: docs/adr/0003, 0004, 0008 and docs/architecture/refactor-roadmap.md steps 1–2."

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Revoking access always stops forwarding (Priority: P1)

An operator revokes a User's Grant (or deletes the User, or manually deletes a Rule). Every forwarding Rule that is no longer authorized stops carrying traffic on the affected edge Client, and all server-side bookkeeping for those Rules is cleaned up — regardless of which of the three paths triggered the removal.

**Why this priority**: Today the Grant-revoke and User-delete cascades only delete stored records; they never notify the connected Client, so a revoked Client keeps forwarding on ports it is no longer authorized to use. This is a live authorization leak and the single most important behavior this slice fixes.

**Independent Test**: With a connected Client forwarding on a granted range, revoke the Grant; verify the Client stops accepting traffic on that range, the Rule is gone from listings and statistics, and a later push to the freed range succeeds. Repeat via User deletion and via manual Rule deletion — outcomes must be identical.

**Acceptance Scenarios**:

1. **Given** a connected Client with an Active Rule authorized by one Grant, **When** an operator revokes that Grant, **Then** the Grant removal and the deletion of every newly unauthorized Rule are committed together, the Client receives and confirms a removal command, and no Rule state, statistics, or owner-cap bookkeeping for the Rule remains.
2. **Given** a connected Client that cannot confirm the removal command, **When** a Grant revocation retires its Rule, **Then** exactly the affected session is disconnected so reconnection rebuilds from the authoritative Rule set, and the durable deletion is never rolled back.
3. **Given** an offline Client with persisted Rules, **When** its owner's Grant is revoked, **Then** the Rules are durably deleted and the Client receives no stale Rules when it later reconnects.
4. **Given** a User who owns Rules on several Clients, **When** the User is deleted, **Then** every owned Rule is retired with the same cleanup and Client convergence as a manual deletion.
5. **Given** any retirement cause, **When** the same retirement is requested again, **Then** the operation is idempotent and reports the already-retired outcome without error.

---

### User Story 2 - Deployment status can be trusted (Priority: P2)

An operator pushing Rules sees deployment status that reflects reality: a status report from an old session or a superseded push can never overwrite the current state, a Rule whose acknowledgement was lost is not forgotten, and a reconnecting Client receives every Rule that should be running.

**Why this priority**: Today a late status report is matched by Rule Identifier alone, so a stale acknowledgement from a previous session can flip current state; Pending Rules are silently excluded from reconnect replay; and a push whose send failed is deleted outright. These integrity gaps undermine every later slice that builds on deployment state.

**Independent Test**: Drive push/acknowledge/reconnect sequences over a loopback control connection with delayed and reordered status messages; verify only the current attempt's status is ever applied and that Pending Rules are redeployed on reconnect.

**Acceptance Scenarios**:

1. **Given** a Rule push whose acknowledgement timed out (Rule remains Pending), **When** the Client reconnects, **Then** the Pending Rule is redeployed under a new correlated attempt and converges to Active or Failed.
2. **Given** a Rule that was retired or superseded by a newer attempt, **When** a status report from an earlier attempt or session arrives, **Then** it is ignored and the current state is unchanged.
3. **Given** a push whose outbound delivery provably never left the server, **When** the send fails, **Then** the Rule remains as durable Pending intent (no delete-on-send-failure) and reconnect replay redeploys it.
4. **Given** two concurrent pushes targeting overlapping listen ranges on one Client, **When** both are validated, **Then** at most one reserves the range; the other is rejected without leaving partial state.
5. **Given** a retired Rule, **When** a traffic-statistics report for its identifier arrives late, **Then** the report is rejected and no statistics entry is recreated.

---

### User Story 3 - Upgrading separates who a Client is from how it authenticates (Priority: P3)

An administrator upgrades an existing deployment. Every known Client transparently gains a roster record with an explicit lifecycle status, separate from its credential. All existing Clients keep connecting with their current credentials; revoked Clients stay revoked. Nothing about day-to-day operation changes yet — this installs the identity foundation later slices build on.

**Why this priority**: The roster/credential split is the schema prerequisite for staged enrollment and for Grant targeting by stable identifier (later slices). It must land early but delivers no new operator-visible capability by itself.

**Independent Test**: Upgrade a data directory created by the previous release containing active and revoked Clients; verify every Client appears in the roster with the correct status, existing credentials still authenticate, and the upgrade is idempotent and crash-safe (re-running or interrupting it leaves a consistent state).

**Acceptance Scenarios**:

1. **Given** a pre-upgrade data directory with active and revoked Clients, **When** the server starts after upgrade, **Then** each Client has exactly one roster record (Active or Revoked) and one credential record of the initial generation whose state matches.
2. **Given** an upgraded deployment, **When** an existing Client connects with its unchanged credential, **Then** authentication and session behavior are identical to before the upgrade.
3. **Given** the upgraded schema, **When** any authorization or identity reference is created, **Then** it can reference only roster records, never credential records.
4. **Given** an upgrade interrupted partway, **When** the server starts again, **Then** the migration completes without duplicating or losing Clients.

---

### User Story 4 - A pinned behavioral baseline protects the refactor (Priority: P4)

A maintainer changing ownership of authorization or deployment logic can rely on a characterization suite that pins today's externally observable behavior — grant-authorization races, all three Rule-retirement paths, status/acknowledgement correlation, and enrollment redemption/rotation recovery — so every unintended behavior change is caught, and every intended change is an explicit, reviewed test update.

**Why this priority**: The roadmap requires these tests before ownership moves; they are an enabler whose value is realized through the other stories and every later slice.

**Independent Test**: The suite runs against the pre-change codebase and passes; each pinned area fails if its current observable behavior is altered.

**Acceptance Scenarios**:

1. **Given** the pre-change codebase, **When** the characterization suite runs, **Then** it passes using real persistence and loopback network connections (no repository or network mocks).
2. **Given** an intended behavior delta shipped by this slice (cascade convergence, stale-status rejection, Pending replay, send-failure retention, late-statistics rejection, manual-delete cleanup parity), **When** the delta lands, **Then** the corresponding characterization test is updated in the same change with the delta called out.

---

### Edge Cases

- Removal command delivery fails mid-batch during a Grant cascade covering several Clients: each affected Client converges independently (confirm or exact-session disconnect); one Client's failure does not stall the others, and durable deletions stand.
- Server restarts between the committed Grant-plus-retirement transaction and runtime convergence: startup hydration rebuilds from the authoritative store, so retired Rules never reappear and their cleanup completes.
- A Client reconnects while its Rules are being retired: the per-Client operation ordering guarantees the reconnect replay observes the post-retirement Rule set.
- A status report arrives whose Rule Identifier matches but whose Client Identifier does not: rejected without state change.
- The same listen range is pushed immediately after a cascade freed it: the retirement convergence is ordered before the new deployment, so the range is genuinely free.
- Backfill encounters a Client present only in billing history (already deleted): billing rows are preserved untouched; no roster record is resurrected.
- Duplicate display names exist at upgrade: roster records are keyed by stable identifier, so names never merge or collide.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST provide a characterization test suite that pins current observable behavior for: grant-authorization/rule-push races, Rule retirement via manual deletion, Grant-revoke cascade, and User-delete cascade, deployment status/acknowledgement correlation, and enrollment redemption and rotation recovery — exercised through real persistence and loopback network connections. Scenarios requiring crafted control-stream timing (status races, delayed or reordered acknowledgements) MUST be driven by a purpose-built test control client speaking the real edge protocol over loopback, not by function-level mocks.
- **FR-002**: All Rule retirement causes (manual deletion, Grant replacement/revocation, User deletion) MUST execute one shared, fail-closed retirement operation carrying a typed cause.
- **FR-003**: Retirement MUST atomically delete desired Rule state and any last-Rule owner-cap state in one transaction, then clear the in-memory overlap entry, aggregate and per-port statistics, and the traffic-aggregator baseline; traffic quotas and traffic history MUST be preserved as billing artifacts.
- **FR-004**: For an online Client, retirement MUST converge through a confirmed removal command or disconnect exactly the affected session; a failed removal notification MUST never roll back the durable deletion. Offline Clients require no transport action.
- **FR-005**: A Grant change and the deletion of every Rule it de-authorizes MUST commit in one transaction, and the resulting retirement convergence MUST be ordered before any later deployment to the freed ranges on the same Client.
- **FR-006**: Post-change authorization re-evaluation (the cascade) MUST retire exactly the Rules no longer covered by any of the owning User's remaining Grants, with no operator-role bypass — matching today's cascade outcomes. Replacing the current synthetic-identity mechanism belongs to the later AccessControl slice, not this one.
- **FR-007**: Every deployment attempt MUST be persisted with a correlation identifier before its Client message is sent; a status report MUST be applied only when Rule Identifier, Client Identifier, and attempt correlation all match the current attempt, and superseded or unknown reports MUST be ignored.
- **FR-008**: Reconnect replay MUST redeploy Pending as well as Active Rules, each under a fresh correlated attempt; Failed Rules MUST NOT be replayed automatically.
- **FR-009**: A push whose outbound delivery provably never left the server MUST retain the Rule as durable Pending intent; the delete-on-send-failure behavior MUST be removed.
- **FR-010**: Overlap validation and durable Rule reservation MUST be serialized per Client so concurrent pushes cannot both reserve one listen range.
- **FR-011**: Statistics ingestion MUST reject reports whose Rule Identifier is unknown or whose Client Identifier does not match, so late reports cannot recreate retired entries.
- **FR-012**: The persistence schema MUST separate the Client roster (stable identifier, display name, address, lifecycle status Awaiting Enrollment / Active / Revoked, credential generation counter, credential-authority fence) from Client credentials (per-generation records with Pending / Active / Revoked state), with at most one Pending and one Active credential per Client.
- **FR-013**: Upgrade MUST backfill every existing Client credential row into one roster record (Active or Revoked, matching current semantics) plus one initial-generation credential record, idempotently and crash-safely; existing credentials MUST keep authenticating unchanged.
- **FR-014**: Authorization and identity references MUST be constrained to target roster records only; no reference may target a credential record.
- **FR-015**: The existing `/v1` operator surface (endpoints, request and response shapes, CLI behavior, Web UI) MUST remain unchanged, except for the six documented behavior deltas: cascades now converge connected Clients, stale status is rejected, Pending Rules replay on reconnect, failed sends retain Pending intent, late statistics reports for unknown or retired Rules are rejected instead of recreating entries, and manual Rule deletion now clears the traffic-aggregator baseline and owner-cap state like every other retirement path. The `/v1` not-found response for deleting an absent Rule keeps its current status code and CLI exit code.
- **FR-016**: The retirement operation MUST be idempotent: retiring an already-retired Rule reports the already-retired outcome without side effects; the `/v1` handler maps that outcome to its existing not-found contract.
- **FR-017**: Until staged enrollment ships, existing enrollment redemption and rotation MUST operate on the new schema by minting the next credential generation directly in Active state — advancing the Client's generation counter and authority fence — with no Pending stage, preserving today's observable redemption and rotation behavior; the Pending credential state remains unused until the staged-enrollment slice.

### Key Entities

- **Client (roster record)**: A known edge node — stable identifier, display name, address, lifecycle status (Awaiting Enrollment / Active / Revoked), credential generation counter, credential-authority fence. Exists independently of any credential.
- **Client Credential**: One generation of authentication material for a Client — generation number, secret digest, Pending / Active / Revoked state. Never a target of authorization references.
- **Rule**: Desired forwarding configuration owned by a User and addressed to a Client; persists as desired presence (Pending / Active / Failed) independent of any single deployment attempt.
- **Deployment Attempt**: One correlated try at converging a Rule onto a Client (initial push, reconnect replay); the unit that status reports must match to be applied.
- **Committed Retirement Batch**: The set of Rules deleted together with a Grant or User change in one transaction, handed to the deployment layer for runtime convergence.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: After a Grant revocation or User deletion, a connected affected Client stops accepting new traffic on de-authorized ranges within 5 seconds, in 100% of end-to-end runs.
- **SC-002**: All three retirement paths leave zero residual Rule state (listings, statistics, owner caps, overlap reservations) — verified by a parity test asserting identical post-conditions across the paths.
- **SC-003**: Under randomized delay/reorder of status reports across reconnects, no superseded report ever alters current Rule state (0 occurrences across the race suite).
- **SC-004**: Upgrading a previous-release data directory preserves connectivity for 100% of existing Clients with no re-enrollment, and roster statuses match prior active/revoked semantics 1:1.
- **SC-005**: The pre-existing operator-surface test suite passes without modification, except tests covering the six documented behavior deltas.
- **SC-006**: The characterization suite covers all four pinned areas; tests outside the documented deltas pass unmodified on both the pre-change and post-change codebase, and each delta's test update lands in the same change as the delta itself.
- **SC-007**: Data-plane throughput and tail latency remain within the constitution's 5% review threshold on the standard benchmarks.

## Assumptions

- Explicit operator retry of Failed Rules, staged enrollment flows (invitation kinds, Pending-credential redemption, handshake-gated promotion), Grant re-targeting to stable identifiers, and the operator `/v2` surface are later slices per `docs/architecture/refactor-roadmap.md`; this slice only installs their schema and lifecycle foundations.
- Roster backfill sources from existing credential rows; Clients that survive only in billing history remain historical and gain no roster record.
- UDP parity and traffic-policy parity characterization tests land with the data-plane slice that moves their ownership (roadmap step 5), not in this slice.
- The edge control protocol is unchanged; existing message fields provide the attempt correlation (per ADR 0003), and the deployment-attempt persistence added for FR-007 is the same schema change FR-008's replay correlation relies on — the two ship together.
- The six behavior deltas shipped by this slice are intentional, approved in the design reviews of 2026-07-11, and are the only permitted observable changes.
- `docs/adr/0003`, `docs/adr/0004`, and `docs/adr/0008` are the binding design authority where this specification is silent.

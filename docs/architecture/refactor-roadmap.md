# Architecture refactor roadmap

The accepted ADR numbers record decisions, not implementation order. The work is one next-product-major program delivered through independently reviewable specifications and commits; the operator HTTP `/v2` cutover ships only when the complete program is ready, and the shipped release contains no `/v1` compatibility adapter. The edge protobuf remains compatible throughout.

## 1. Characterize current behavior

Add migration, authorization-race, Rule-retirement, UDP parity, traffic-policy parity, enrollment-recovery, and production-path performance tests before moving ownership of the respective subsystem. Each characterization area lands with the slice that moves that ownership: authorization, retirement, and enrollment recovery in the foundations slice; UDP parity and traffic-policy parity with the data-plane slice. These tests use real SQLite and loopback sockets rather than repository or network mocks.

## 2. Install schema and lifecycle foundations

First split the Client roster from Client credentials and backfill existing rows as Active or Revoked, including credential generations and authority fences. This is the schema prerequisite from ADR 0008; no Grant foreign key may target `client_credentials`. In parallel at the code level, introduce the ADR 0003/0004 `RuleDeployment` retirement core, per-Client overlap serialization, committed-retirement batches, and late-status rejection while preserving the existing operator surface.

## 3. Cut identity and authorization to stable identifiers

Apply the ADR 0001 Grant parent/target migration against `clients`, including wildcard, unique, duplicate-name, and unresolved legacy cases. Move Grant mutation and Rule authorization behind ADR 0002 `AccessControl`, then route every Rule stage, retry, replay, status, and retirement effect through `RuleDeployment`. Client Name bridges can be deleted only after all internal callers use Client Identifiers.

## 4. Complete staged enrollment

Finish ADR 0008 invitation kinds and states, Pending credential redemption, handshake-gated promotion, generation-fenced session registration, revoke/delete cancellation, and atomic Client bundle replacement. Existing edge protobuf fields are sufficient. Only Active or Revoked Clients are provisioned authorization targets.

## 5. Unify the data plane

Implement ADR 0005 before ADR 0006: move single-target and multi-target UDP into one `UdpRuleRuntime`, prove shutdown and performance parity, and delete the legacy multi-target path. Then replace distributed limiter/quota handles with `RuleTrafficPolicy`, `FlowPermit`, and `BytePermit`, including bounded hot updates for already active transfers.

## 6. Publish the operator API v2

After the final domain shapes are stable, implement ADR 0007 Wire Projections, migrate HTTP, CLI, and Web UI together, generate committed TypeScript definitions, and remove `/v1`. Adding `ts-rs` remains a separate dependency-approval gate after verifying its maintained release, serde features, and Rust 1.88 compatibility. The release gate includes Rust formatting and clippy, focused tests for every touched subsystem, the Web UI build and generated-tree check, migration tests, e2e enrollment and Rule lifecycle tests, and the five-percent data-plane performance review threshold.

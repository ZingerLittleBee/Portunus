---
status: accepted
---

# Own operator Wire Projections in Rust

The operator API moves to `/v2` and uses dedicated Rust Wire Projections as its only transport contract. Axum handlers and the Rust operator CLI share these request, query, view, and error types. Domain entities, persistence rows, and runtime snapshots are projected deliberately and are never serialized directly. Rule and statistics responses become typed projections instead of dynamically mutated `serde_json::Value` maps. Historical persistence compatibility remains behind the domain boundary and does not leak into the new wire contract.

The Web UI imports committed TypeScript definitions generated from the Rust projections with `ts-rs`; it does not maintain a parallel DTO file. Generated types cover serde naming and tagged-enum representations, while UI Read Models remain handwritten only for intentional joins and presentation. The generator does not provide runtime validation, so transport code does not pretend otherwise. Known contract fields use closed types; `unknown` is reserved for intentionally open extension data such as audit details.

Rule deployment state uses a lower-case discriminated union. Response fields whose value is known to be absent are present as `null`; request omission and explicit nullability are decided independently per field. Opaque identifiers are strings. Rule Identifiers, byte totals, quotas, bandwidth values, and unbounded counters use decimal strings at the JSON boundary to avoid JavaScript precision loss; UI adapters convert them to `bigint` or range-checked chart numbers. Wall-clock strings remain RFC 3339 and bounded Unix-millisecond values may remain JSON numbers.

An explicit exporter owns a root-type registry and writes dependency-aware output to a configured directory. `make wire-types` refreshes `webui/src/api/generated/` atomically, while `make wire-types-check` generates into a temporary directory and compares the complete committed tree, including stale-file detection. CI runs the check and TypeScript compilation consumes only generated DTOs. Automatic derive-time export never writes into the source tree during ordinary Rust tests.

`ts-rs` is a new dependency and is not added during this design pass. Implementation must verify the selected maintained release, required serde compatibility features, and compatibility with Rust 1.88 before the repository's dependency-approval gate. Current official documentation confirms serde-tagged enums, optional and nullable policies, dependency-aware export, and configurable output directories; the architecture does not rely on unsupported runtime validation or dynamic JSON inference.

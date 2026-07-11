# Quickstart: Deployment & Roster Foundations

## Run the characterization suite

```sh
# All server integration tests (includes the four characterization areas)
PORTUNUS_SKIP_WEBUI=1 cargo test -p portunus-server --tests

# One area
PORTUNUS_SKIP_WEBUI=1 cargo test -p portunus-server --test characterization_retirement

# Process-level convergence pins
cargo test -p portunus-e2e
```

## Verify the migration on a real fixture

```sh
PORTUNUS_SKIP_WEBUI=1 cargo test -p portunus-server migration_v014
# Fixture: pre-upgrade state.db with active+revoked clients, duplicate names,
# billing-only client ids. Asserts idempotency (run twice) and auth round-trip.
```

## Watch the six deltas

Each delta has one characterization test updated in the same commit as the
delta itself; `git log --oneline -- crates/portunus-server/tests/` shows the
pairing. Everything else in the pre-existing operator suite must pass
unmodified (SC-005).

## Gates before merge

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo test --workspace
cargo bench -p portunus-forwarder --bench data_plane   # ≤5% (SC-007)
```

Credential/token handling is touched ⇒ second reviewer with security context
(Constitution, Development Workflow).

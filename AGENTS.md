# AGENTS.md

Guidance for AI coding assistants (Codex, Cursor, Claude Code, etc.)
working in this repository. Kept in sync with `CLAUDE.md`.

## Repository status

Stable release line. Latest tag is **v2.2.0** (2026-06-14, see
`CHANGELOG.md`); the default branch is `main`. Everything through
`015-client-stable-id` has shipped: that workspace-wide refactor — a
system-generated, stable, opaque `ClientId` (ULID) that replaces the
overloaded `client_name` as the identity / URL / primary-key /
correlation key, demoting `client_name` to a free-form display label —
landed as **v2.0.0** (2026-06-03). v2.1.0 then added one-command client
onboarding (`install.sh --enroll`, Docker self-enrollment), and **v2.2.0**
hardened operator RBAC (grant-scoped `GET /v1/clients`, superadmin-only
Metrics page) and shipped a Web UI QA pass — no wire/schema change.
Earlier,
v1.6.x–v1.9.1 added the standalone stats TUI, forwarder hardening (UDP
HOL, time-boxed PROXY prelude, bounded DNS cache, accept-loop backoff),
the AGPL relicense + static `musl` Linux binaries, the Railway
image-based deploy template, and a Web UI pass (in-dialog forms, split
Live/History audit views).

There is **no active in-flight feature**. The SPECKIT block at the bottom
of this file documents the now-shipped 015 baseline; verify any claim
against `git log` / `CHANGELOG.md`.

## Architecture

Rust workspace, edition 2024, MSRV 1.88. Eight crates under `crates/`:

- `portunus-proto` — gRPC schema (tonic-prost generated).
- `portunus-core` — shared IDs, errors, config, log-redaction.
- `portunus-forwarder` — shared data-plane library (TCP/UDP forwarders,
  resolver, shutdown). Consumed by both `portunus-client` and
  `portunus-standalone`. No `tonic` / `prost` / `portunus-proto`
  dependencies — proto-free.
- `portunus-auth` — `Authenticator` trait + token store.
- `portunus-server` — control-plane binary: gRPC + operator HTTP +
  Prometheus + embedded Web UI (rust-embed).
- `portunus-client` — edge binary: bidi gRPC stream + TCP/UDP forwarding.
- `portunus-standalone` — TOML-driven TCP/UDP forwarder binary with no
  gRPC control plane. Reuses `portunus-forwarder` end-to-end. See
  `crates/portunus-standalone/contrib/` for deployment templates and
  `docs/content/docs/configuration/standalone.mdx` for the user guide.
- `portunus-e2e` — process-level integration tests.

`webui/` is a React + Vite + TypeScript SPA compiled to `webui/dist/`
and embedded into `portunus-server` at compile time. There is no runtime
Node dependency on the deployment host.

Persistent server state lives in `<data-dir>/state.db` (SQLite,
bundled). Auth model is **TLS + bearer token**, not mTLS (Constitution
v2.0+ — see `.specify/memory/constitution.md`).

## Common commands

Prefer the `Makefile` over raw cargo for everyday work (run `make help`
for the full list):

```sh
make dev          # hot-reload backend + Vite UI together (http://localhost:5173)
make backend      # backend only, PORTUNUS_SKIP_WEBUI=1 (pair with `make ui`)
make ui           # Vite dev server only, proxies /v1 → 127.0.0.1:7080
make serve        # release server with embedded UI on http://127.0.0.1:7080
make test         # server lib tests + auth/password contract tests
make test-csrf    # focused CSRF unit tests (fast)
make coverage     # Rust line coverage (cargo-llvm-cov, excludes e2e)
make standalone        # build portunus-standalone binary
make standalone-check  # validate every tests/fixtures/valid_*.toml
make clean        # nuke /tmp/portunus-dev (forces re-bootstrap)
```

Raw cargo when working across the workspace:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo bench -p portunus-forwarder --bench data_plane # compares to v0.1.0 baseline
```

Run a single test:

```sh
PORTUNUS_SKIP_WEBUI=1 cargo test -p portunus-server --lib operator::csrf::tests::same_origin_allowed
```

Web UI commands (from `webui/`):

```sh
pnpm install --frozen-lockfile
pnpm dev          # Vite dev server on :5173, expects backend on :7080
pnpm build        # tsc -b && vite build && size-limit (≤ 500 KB gz)
```

## Non-obvious patterns

- **`PORTUNUS_SKIP_WEBUI=1`** is required to build/run/test
  `portunus-server` without first running `pnpm build` in `webui/`. The
  `build.rs` of `portunus-server` errors if `webui/dist/index.html` is
  missing unless this env var is set. `make dev`/`make backend`/`make
  test` all set it.
- **Vite proxy is hard-coded** to `127.0.0.1:7080` in
  `webui/vite.config.ts`. Changing `LISTEN=` for `make dev` requires
  syncing that file too.
- **First-run bootstrap**: `make dev` auto-creates `_superadmin` and
  prints a `temporary_password=…` banner. Login at http://localhost:5173.
  The marker `$(DATA_DIR)/.dev-credentials-set` prevents re-bootstrap;
  `make clean` removes it.
- **Strict lints**: workspace sets `clippy::pedantic = warn`. CI gates
  on `-D warnings`. See `[workspace.lints.clippy]` in `Cargo.toml` for
  the intentional `allow` list and the reason each is allowed — do not
  remove an `allow` without re-reading that comment.
- **Test coverage** is measured with `cargo-llvm-cov` via `make coverage`
  (`cargo llvm-cov --workspace --exclude portunus-e2e`). The agreed target
  is **≥95% line coverage on unit-testable logic files**, counting each
  crate's own `tests/` integration tests but excluding the process-level
  `portunus-e2e` crate. Entry / wiring code is carved out and left to
  integration + e2e: `main.rs`, `serve.rs`, CLI dispatchers, the gRPC
  service / interceptor, axum HTTP handlers, `client/control.rs`, and
  socket-runtime / TUI loops. A few logic files sit below 95% at a
  practical ceiling (signal handling, the enrollment RPC body, resolver
  network paths, DB-corruption defensive arms, the audit-retention sleep
  loop) — don't chase those under `-D unsafe_code` / the no-flaky-test
  rule. There is **no CI coverage gate** today; `make coverage` is a local
  check.
- **Data-plane perf gate**: `.github/workflows/bench.yml` runs
  `cargo bench -p portunus-forwarder --bench data_plane` and hard-fails
  PRs whose median regresses by >50% vs
  `crates/portunus-forwarder/benches/baselines/v0.1.0.json` (via
  `scripts/bench_regression_gate.py --max-regression-pct 50`). The
  Constitution's Principle II is the stricter *review* gate: any >5%
  throughput/p99 regression must be justified in the PR.
- **Operator HTTP listener is loopback-pinned** at startup. Remote
  access is an operator concern (SSH tunnel or reverse proxy with auth).
- **Data-plane reject/throttle events are tracing-only** — they do NOT
  enter the SQLite operator audit ring (mirrors v0.9 D13 / v0.10 / v0.11
  invariant).
- **Linux release artifacts are static `musl` binaries**, not glibc.
  `.github/workflows/release.yml` builds `x86_64`/`aarch64-unknown-linux-musl`
  natively (each runner builds its own arch — no cross-compilation) with
  `musl-tools`; aws-lc-sys's cmake C build uses `CC_<target>=musl-gcc`.
  One binary runs on every Linux distro — glibc,
  Alpine/musl, busybox — and `install.sh` downloads the musl artifact.
  Docker images base on `distroless/static`. macOS stays native `cargo
  build`. Caveat: `recvmmsg`/`sendmmsg` flags are `c_int` on glibc but
  `u32` on musl, so `forwarder/udp/batch.rs` casts `MSG_DONTWAIT as _`
  to compile on both — preserve that when touching the UDP batch path.

## Spec-driven workflow

This repo uses speckit for feature work: each
`specs/NNN-feature-name/` directory contains `spec.md`, `plan.md`,
`tasks.md`, `contracts/`. The SPECKIT block in this file is regenerated
when a new feature is created via `/speckit-specify`. Historical feature
plans (v0.1.0 – v0.11.0) remain in `specs/` for reference.

## Documentation pointers

- `README.md` — install, basic flow, operator API entry points.
- `Makefile` — every target has a `##` help comment (try `make help`).
- `docs/content/docs/` — Fumadocs/MDX user & ops docs (configuration,
  features, CLI, deploy). Replaces the old `docs/runbook.md` (removed);
  the published docs site is built from this tree.
- `webui/README.md` — frontend toolchain & bundle-size budget.
- `.specify/memory/constitution.md` — project principles (auth model,
  perf gates).

<!-- SPECKIT START -->
Active feature: `016-deployment-roster-foundations` (in flight, planned
2026-07-11). Slice 1 of the next-major architecture program: a
characterization suite pinning current behavior, the client
roster/credential schema split (V014/V015, ADR 0008 prerequisite), and the
`RuleDeployment` retirement core (ADR 0003/0004) — one fail-closed
retirement operation for manual delete / grant-revoke cascade / user-delete
cascade, persisted deployment-attempt correlation via the existing
`RuleStatus.request_id` echo (no wire change), and Pending replay on
reconnect. The `/v1` operator surface and edge protobuf are frozen except
six documented behavior deltas (spec FR-015 / contracts/operator-v1-invariance.md).

Feature artifacts (read before touching this work):
- `specs/016-deployment-roster-foundations/plan.md` — Technical Context +
  Constitution Check (PASS, no violations).
- `specs/016-deployment-roster-foundations/spec.md` — FR-001..FR-017,
  SC-001..SC-007; six permitted deltas in FR-015.
- `specs/016-deployment-roster-foundations/research.md` — R-001..R-009,
  code-verified decisions (attempt correlation, two-step migration,
  single-transaction cascade, interim enrollment, test harness).
- `data-model.md`, `contracts/` (migration-roster-split, rule-deployment,
  operator-v1-invariance), `quickstart.md` in the same directory.

Program-wide design authority: `docs/adr/0001`..`0008` (accepted),
`docs/architecture/refactor-roadmap.md` (implementation order; operator
`/v2` hard cut ships only when the whole program is ready), `CONTEXT.md`
(domain vocabulary).

Shipped baseline (do not re-derive): `015-client-stable-id`, released as
v2.0.0 (2026-06-03) — a system-generated, stable, opaque `ClientId` (ULID)
took over the identifier / URL / primary-key / correlation roles;
`client_name` is display-only and non-unique; SQLite V011/V012 re-keyed
seven `client_name`-keyed tables to `client_id`; operator HTTP/CLI/Web UI
address clients by id; the Prometheus `client` label keeps the
human-readable name. Details: `specs/015-client-stable-id/` and
`docs/refactor-client-id-handoff.md`.

Inherited baselines (see each spec's plan.md, do not re-derive):
`014-udp-centralized-demux` (UDP rule runtime + flow registry), v0.13
traffic quotas, `012-tcp-zero-copy-splice`, `011-rate-limiting-qos`,
`010-proxy-protocol-and-peek-histogram`, `009-tls-sni-routing`,
`008-sqlite-storage`, `007-multi-target-failover`, `006-management-web-ui`,
`005-multi-user-rbac`, `004-udp-forward`, `003-domain-name-forward`,
`002-port-range-forward`, `001-tcp-forward-mvp`.

Project-wide governance: `.specify/memory/constitution.md` (currently
v2.0.2 — TLS + bearer token, NOT mTLS; SQLite as bundled persistence;
`splice` permitted as soft optimization under `TODO(KERNEL_OFFLOAD)`).
<!-- SPECKIT END -->

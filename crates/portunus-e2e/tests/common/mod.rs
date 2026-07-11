//! Common helpers shared across e2e test files.
//!
//! - [`spawn_server`] launches the `portunus-server` binary against a fresh
//!   temp data dir.
//! - [`spawn_client`] launches the `portunus-client` binary against a bundle
//!   path produced by the enrollment flow.
//!
//! Both helpers return a handle that kills the child on drop, so tests can
//! assert on side-effects without leaking processes.

#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

pub fn fresh_tempdir(label: &str) -> TempDir {
    TempDir::new().unwrap_or_else(|e| panic!("tempdir for {label}: {e}"))
}

/// Env var that overrides the `RUST_LOG` passed to spawned `portunus-*`
/// binaries. Useful for VPS / CI triage without patching test code.
/// Currently honored by [`spawn_server_with_toml`] and [`spawn_client`];
/// other test files that call `cmd_for(...)` directly do not yet honor
/// this — TODO if/when triage need broadens.
const E2E_RUST_LOG_ENV: &str = "E2E_RUST_LOG";

fn rust_log_env() -> String {
    std::env::var(E2E_RUST_LOG_ENV).unwrap_or_else(|_| "info".into())
}

/// Locate a workspace binary built by `cargo test` without relying on
/// `CARGO_BIN_EXE_*` env vars (which Cargo only injects for binaries that
/// belong to the *current* package, not workspace siblings).
pub fn workspace_bin(name: &str) -> PathBuf {
    // CARGO_MANIFEST_DIR points to portunus-e2e/. Walk up to the workspace
    // root, then descend into target/<profile>/<name>.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root resolvable")
        .to_path_buf();
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map_or_else(|_| workspace_root.join("target"), PathBuf::from);
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    // Tests run under the same profile that built them; check both.
    for profile in ["debug", "release"] {
        let candidate = target_dir.join(profile).join(&exe);
        if candidate.exists() {
            return candidate;
        }
    }
    // Last resort: the binary may not have been built yet (e.g., cross-crate
    // dev-dep on a `[[bin]]` target doesn't trigger a build). Build it now.
    let status = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--quiet")
        .arg("-p")
        .arg(name)
        .arg("--bin")
        .arg(name)
        .status()
        .unwrap_or_else(|e| panic!("cargo build --bin {name} failed to launch: {e}"));
    assert!(status.success(), "cargo build --bin {name} failed");
    let candidate = target_dir.join("debug").join(&exe);
    assert!(
        candidate.exists(),
        "binary still missing after build: {}",
        candidate.display()
    );
    candidate
}

fn cmd_for(name: &str) -> Command {
    Command::new(workspace_bin(name))
}

pub struct ServerHandle {
    pub child: Child,
    pub data_dir: TempDir,
    pub stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl ServerHandle {
    /// Search the captured stderr lines for the most recent value of `field`
    /// in the structured event whose `event` field equals `event_name`.
    pub fn read_field(&self, event_name: &str, field: &str) -> Option<String> {
        let lines = self.stderr_lines.lock().unwrap();
        for line in lines.iter().rev() {
            let v: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            // tracing-subscriber's JSON layer puts the message under `fields`.
            let fields = v.get("fields")?;
            if fields.get("event").and_then(|x| x.as_str()) == Some(event_name)
                && let Some(val) = fields.get(field).and_then(|x| x.as_str())
            {
                return Some(val.to_string());
            }
        }
        None
    }

    /// Block (with timeout) until the server logs `server.listening`, then
    /// return `(grpc_addr, operator_http_addr)`.
    pub fn wait_listening(&self, timeout: Duration) -> Option<(String, String)> {
        wait_for(timeout, || {
            let grpc = self.read_field("server.listening", "grpc")?;
            let http = self.read_field("server.listening", "operator_http")?;
            Some((grpc, http))
        })
    }

    /// Same as [`Self::wait_listening`] but additionally returns the
    /// `metrics` endpoint advertised in the `server.listening` event.
    pub fn wait_listening_full(&self, timeout: Duration) -> Option<(String, String, String)> {
        wait_for(timeout, || {
            let grpc = self.read_field("server.listening", "grpc")?;
            let http = self.read_field("server.listening", "operator_http")?;
            let metrics = self.read_field("server.listening", "metrics")?;
            Some((grpc, http, metrics))
        })
    }

    /// Kill the running server process and start a fresh one on the SAME
    /// data dir (016 T017 hydration scenarios). Replaces `child` and the
    /// stderr buffer in place, so a subsequent [`Self::wait_listening`]
    /// reads the NEW process's `server.listening` event. Callers that need
    /// a stable client-facing endpoint across the restart must pin
    /// `control_listen` in server.toml instead of `:0`.
    pub fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut cmd = cmd_for("portunus-server");
        cmd.arg("--data-dir")
            .arg(self.data_dir.path())
            .arg("serve")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("RUST_LOG", rust_log_env());
        let mut child = cmd.spawn().expect("respawn portunus-server");
        let stderr = child.stderr.take().expect("server stderr piped");
        self.stderr_lines = capture_stderr(stderr);
        self.child = child;
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn capture_stderr(stderr: ChildStderr) -> Arc<Mutex<Vec<String>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_clone = Arc::clone(&buf);
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            buf_clone.lock().unwrap().push(line);
        }
    });
    buf
}

pub struct ClientHandle {
    pub child: Child,
    pub stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl ClientHandle {
    pub fn stderr_contains(&self, needle: &str) -> bool {
        let lines = self.stderr_lines.lock().unwrap();
        lines.iter().any(|l| l.contains(needle))
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 005-multi-user-rbac: every operator HTTP request now requires
/// `Authorization: Bearer <token>`. The e2e tests bootstrap a single
/// reserved-`_legacy` superadmin via the `operator_token` server.toml
/// shortcut and reuse this constant on every helper request.
pub const TEST_OPERATOR_TOKEN: &str = "test-operator-token-005";

fn auth_header() -> (&'static str, &'static str) {
    ("Authorization", "Bearer test-operator-token-005")
}

/// Launch `portunus-server serve` against a fresh temp data dir.
/// Caller is responsible for waiting for readiness (e.g., by polling the
/// operator HTTP listener).
pub fn spawn_server(extra_args: &[&str]) -> ServerHandle {
    spawn_server_with_toml(None, extra_args)
}

/// 004-udp-forward T058/T059 helper: write a fully-formed `server.toml`
/// (mirroring the binary's default listener shape — LOCALHOST:0
/// for all three sockets so e2e tests don't collide on shared ports)
/// with the supplied extra TOML lines spliced in.
pub fn spawn_server_with_toml(extra_toml: Option<&str>, extra_args: &[&str]) -> ServerHandle {
    // 008-sqlite-storage T034 — every spawned server gets its own
    // isolated SQLite data dir so parallel test runners don't fight
    // over the state.db lockfile.
    let data_dir = fresh_tempdir("server data");
    // 005-multi-user-rbac T025: every test now needs a server.toml so we can
    // inject `operator_token = "..."`, which auto-bootstraps a `_legacy`
    // superadmin on first start. Without this, every operator HTTP call
    // would 503 with `bootstrap_required`.
    let data = data_dir.path();
    let extra = extra_toml.unwrap_or("");
    let body = format!(
        "control_listen = \"127.0.0.1:0\"\n\
         operator_http_listen = \"127.0.0.1:0\"\n\
         metrics_listen = \"127.0.0.1:0\"\n\
         operator_token = \"{TEST_OPERATOR_TOKEN}\"\n\
         {extra}\n",
    );
    std::fs::write(data.join("server.toml"), body).expect("write server.toml");
    let mut cmd = cmd_for("portunus-server");
    cmd.arg("--data-dir")
        .arg(data_dir.path())
        .arg("serve")
        .args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", rust_log_env());
    let mut child = cmd.spawn().expect("spawn portunus-server");
    let stderr = child.stderr.take().expect("server stderr piped");
    let stderr_lines = capture_stderr(stderr);
    ServerHandle {
        child,
        data_dir,
        stderr_lines,
    }
}

/// Spawn a server against a pre-populated data dir (the dir must already
/// carry a server.toml). Used by tests that need full control of the
/// listener config — e.g. a pinned `control_listen` port that survives a
/// [`ServerHandle::restart`].
pub fn spawn_server_in_dir(data_dir: TempDir) -> ServerHandle {
    let mut cmd = cmd_for("portunus-server");
    cmd.arg("--data-dir")
        .arg(data_dir.path())
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", rust_log_env());
    let mut child = cmd.spawn().expect("spawn portunus-server");
    let stderr = child.stderr.take().expect("server stderr piped");
    let stderr_lines = capture_stderr(stderr);
    ServerHandle {
        child,
        data_dir,
        stderr_lines,
    }
}

/// Launch `portunus-client --bundle <path>`.
pub fn spawn_client(bundle_path: &Path, extra_args: &[&str]) -> ClientHandle {
    let mut cmd = cmd_for("portunus-client");
    cmd.arg("--bundle")
        .arg(bundle_path)
        .args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", rust_log_env());
    let mut child = cmd.spawn().expect("spawn portunus-client");
    let stderr = child.stderr.take().expect("client stderr piped");
    let stderr_lines = capture_stderr(stderr);
    ClientHandle {
        child,
        stderr_lines,
    }
}

/// Hit the *running* server's loopback HTTP `GET /v1/clients` and return the
/// parsed JSON array.  We must use the live server because connected-client
/// state is in-memory — the CLI's offline `list-clients` would always show
/// `connected: false`.
pub fn list_clients_http(operator_http_addr: &str) -> serde_json::Value {
    let url = format!("http://{operator_http_addr}/v1/clients");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .header(k, v)
        .send()
        .expect("GET /v1/clients");
    assert!(
        resp.status().is_success(),
        "list-clients HTTP failed: {resp:?}"
    );
    resp.json().expect("parse JSON body")
}

/// Create an enrollment via the operator HTTP API and return its one-time
/// `portunus://…` URI **without** redeeming it (so the caller can drive
/// self-bootstrap). Mirrors the URI extraction in `provision_client_http`.
pub fn create_enrollment_uri(operator_http_addr: &str, name: &str) -> String {
    let endpoint = format!("http://{operator_http_addr}/v1/client-enrollments");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&endpoint)
        .header(k, v)
        .json(&serde_json::json!({ "name": name, "address": "127.0.0.1" }))
        .send()
        .expect("POST /v1/client-enrollments");
    assert!(
        resp.status().is_success(),
        "enrollment HTTP failed: {resp:?}"
    );
    let enrollment: serde_json::Value = resp.json().expect("parse enrollment JSON");
    let command = enrollment["command"].as_str().expect("enrollment command");
    command
        .split_once('\'')
        .and_then(|(_, rest)| rest.rsplit_once('\'').map(|(uri, _)| uri.to_string()))
        .expect("extract enrollment URI")
}

/// Enroll a client via the running server's HTTP + unauthenticated gRPC APIs.
/// Returns the path to the written `<name>.bundle.json`.
pub fn provision_client_http(operator_http_addr: &str, name: &str) -> PathBuf {
    let uri = create_enrollment_uri(operator_http_addr, name);
    let out_dir = fresh_tempdir("bundle out").keep();
    let path = out_dir.join(format!("{name}.bundle.json"));
    let status = cmd_for("portunus-client")
        .arg("enroll")
        .arg(uri)
        .arg("--out")
        .arg(&path)
        .status()
        .expect("run portunus-client enroll");
    assert!(
        status.success(),
        "portunus-client enroll failed: {status:?}"
    );
    path
}

/// Launch `portunus-client --bundle <path>` with `PORTUNUS_ENROLL_URI` set
/// and no bundle on disk yet, exercising the first-boot self-bootstrap path.
pub fn spawn_client_self_enroll(bundle_path: &Path, enroll_uri: &str) -> ClientHandle {
    let mut cmd = cmd_for("portunus-client");
    cmd.arg("--bundle")
        .arg(bundle_path)
        .env("PORTUNUS_ENROLL_URI", enroll_uri)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", rust_log_env());
    let mut child = cmd.spawn().expect("spawn portunus-client");
    let stderr = child.stderr.take().expect("client stderr piped");
    let stderr_lines = capture_stderr(stderr);
    ClientHandle {
        child,
        stderr_lines,
    }
}

/// Push a rule via the running server's HTTP API. Returns the
/// `(http_status, parsed_body)` so the caller can assert specifics.
pub fn push_rule_http(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    target_host: &str,
    target_port: u16,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    push_rule_http_full(
        operator_http_addr,
        client,
        listen_port,
        None,
        target_host,
        target_port,
        None,
        ack_timeout_secs,
    )
}

/// Range-aware push (002-port-range-forward). When `listen_port_end` and
/// `target_port_end` are `Some`, both fields are sent — the server
/// enforces co-presence and equal length. Backwards-compatible with
/// the pre-002 `push_rule_http` shape: pass `None` for both ends to
/// get the v0.1.0 single-port body.
#[allow(clippy::too_many_arguments)]
pub fn push_rule_http_full(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    listen_port_end: Option<u16>,
    target_host: &str,
    target_port: u16,
    target_port_end: Option<u16>,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("http://{operator_http_addr}/v1/rules");
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "target_host": target_host,
        "target_port": target_port,
        "protocol": "tcp",
    });
    if let Some(end) = listen_port_end {
        body["listen_port_end"] = serde_json::Value::Number(end.into());
    }
    if let Some(end) = target_port_end {
        body["target_port_end"] = serde_json::Value::Number(end.into());
    }
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .json(&body)
        .send()
        .expect("POST /v1/rules");
    let status = resp.status();
    let body: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// 004-udp-forward T026 helper: push a single-port rule with an
/// explicit `protocol` (e.g. `"udp"`). Returns the standard
/// `(status, body)` pair so callers can assert specifics.
#[allow(dead_code)]
pub fn push_rule_http_with_protocol(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    target_host: &str,
    target_port: u16,
    protocol: &str,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("http://{operator_http_addr}/v1/rules");
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "target_host": target_host,
        "target_port": target_port,
        "protocol": protocol,
    });
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .json(&body)
        .send()
        .expect("POST /v1/rules");
    let status = resp.status();
    let body: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// 004-udp-forward T049 helper: push a range rule with an explicit
/// `protocol`. Combines `push_rule_http_full` (range fields) with
/// `push_rule_http_with_protocol` (protocol field).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn push_rule_http_range_with_protocol(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    listen_port_end: u16,
    target_host: &str,
    target_port: u16,
    target_port_end: u16,
    protocol: &str,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("http://{operator_http_addr}/v1/rules");
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "listen_port_end": listen_port_end,
        "target_host": target_host,
        "target_port": target_port,
        "target_port_end": target_port_end,
        "protocol": protocol,
    });
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .json(&body)
        .send()
        .expect("POST /v1/rules");
    let status = resp.status();
    let body: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// 003-domain-name-forward T037 helper: push with explicit
/// `prefer_ipv6` field. Single-port shape only (DNS rules in US3
/// don't exercise port ranges).
#[allow(dead_code)]
pub fn push_rule_http_with_prefer_ipv6(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    target_host: &str,
    target_port: u16,
    prefer_ipv6: Option<bool>,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("http://{operator_http_addr}/v1/rules");
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "target_host": target_host,
        "target_port": target_port,
        "protocol": "tcp",
    });
    if let Some(v) = prefer_ipv6 {
        body["prefer_ipv6"] = serde_json::Value::Bool(v);
    }
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .json(&body)
        .send()
        .expect("POST /v1/rules");
    let status = resp.status();
    let body: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// 007-multi-target-failover (T018) helper: push a multi-target rule
/// via the new `targets[]` body shape. `targets` is `(host, port)`
/// pairs; priority defaults to row index server-side.
#[allow(dead_code)]
pub fn push_rule_http_targets(
    operator_http_addr: &str,
    client: &str,
    listen_port: u16,
    targets: &[(&str, u16)],
    health_check_interval_secs: Option<u32>,
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("http://{operator_http_addr}/v1/rules");
    let targets_json: Vec<serde_json::Value> = targets
        .iter()
        .map(|(host, port)| {
            serde_json::json!({
                "host": host,
                "port": port,
            })
        })
        .collect();
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "protocol": "tcp",
        "targets": targets_json,
    });
    if let Some(hci) = health_check_interval_secs {
        body["health_check_interval_secs"] = serde_json::Value::Number(hci.into());
    }
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .json(&body)
        .send()
        .expect("POST /v1/rules");
    let status = resp.status();
    let body: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    (status, body)
}

pub fn remove_rule_http(operator_http_addr: &str, rule_id: u64) -> reqwest::StatusCode {
    let url = format!("http://{operator_http_addr}/v1/rules/{rule_id}");
    let (k, v) = auth_header();
    reqwest::blocking::Client::new()
        .delete(&url)
        .header(k, v)
        .send()
        .expect("DELETE /v1/rules/{rule_id}")
        .status()
}

pub fn list_rules_http(operator_http_addr: &str, client_filter: Option<&str>) -> serde_json::Value {
    let mut url = format!("http://{operator_http_addr}/v1/rules");
    if let Some(c) = client_filter {
        url = format!("{url}?client={c}");
    }
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .header(k, v)
        .send()
        .expect("GET /v1/rules");
    assert!(
        resp.status().is_success(),
        "list-rules HTTP failed: {resp:?}"
    );
    resp.json().expect("parse JSON body")
}

/// Revoke a client via the running server's HTTP API. 015-client-stable-id:
/// client-scoped routes address the client by its stable `client_id`, so we
/// resolve the id from the live clients list by display name first.
pub fn revoke_http(operator_http_addr: &str, name: &str) -> reqwest::StatusCode {
    let client_id = client_id_for_name(operator_http_addr, name);
    let url = format!("http://{operator_http_addr}/v1/clients/{client_id}/revoke");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .post(&url)
        .header(k, v)
        .send()
        .expect("POST revoke");
    resp.status()
}

/// 015-client-stable-id (US2): identity-safe rename. Resolves the client's
/// stable id from its current display name, then `PATCH`es the new name.
/// Returns the HTTP status.
pub fn rename_http(
    operator_http_addr: &str,
    current_name: &str,
    new_name: &str,
) -> reqwest::StatusCode {
    let client_id = client_id_for_name(operator_http_addr, current_name);
    let url = format!("http://{operator_http_addr}/v1/clients/{client_id}/name");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .patch(&url)
        .header(k, v)
        .json(&serde_json::json!({ "client_name": new_name }))
        .send()
        .expect("PATCH client name");
    resp.status()
}

/// Resolve a client's stable `client_id` from its display name via the live
/// `GET /v1/clients` list. Panics if no client carries that name.
pub fn client_id_for_name(operator_http_addr: &str, name: &str) -> String {
    let clients = list_clients_http(operator_http_addr);
    clients
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|c| c["client_name"].as_str() == Some(name))
                .and_then(|c| c["client_id"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("no client_id for client_name={name}"))
}

/// Fetch the rule-stats snapshot for `rule_id`. Returns `None` if the server
/// answers 404 (no `StatsReport` observed yet) so callers can spin in
/// `wait_for`.
pub fn rule_stats_http(operator_http_addr: &str, rule_id: u64) -> Option<serde_json::Value> {
    let url = format!("http://{operator_http_addr}/v1/rules/{rule_id}/stats");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .header(k, v)
        .send()
        .expect("GET /v1/rules/{rule_id}/stats");
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return None;
    }
    assert!(resp.status().is_success(), "rule-stats failed: {resp:?}");
    Some(resp.json().expect("parse JSON body"))
}

/// Same as [`rule_stats_http`] but appends `?per_port=true` to opt into
/// the per-port detail surfaced for range rules (002-port-range-forward,
/// T046). Returns `None` if the server has no cached stats yet.
pub fn rule_stats_http_per_port(
    operator_http_addr: &str,
    rule_id: u64,
) -> Option<serde_json::Value> {
    let url = format!("http://{operator_http_addr}/v1/rules/{rule_id}/stats?per_port=true");
    let (k, v) = auth_header();
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .header(k, v)
        .send()
        .expect("GET /v1/rules/{rule_id}/stats?per_port=true");
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return None;
    }
    assert!(resp.status().is_success(), "rule-stats failed: {resp:?}");
    Some(resp.json().expect("parse JSON body"))
}

/// Fetch raw `/metrics` body from the metrics endpoint. Used by the
/// observability tests to assert collector shapes.
pub fn fetch_metrics_text(metrics_addr: &str) -> String {
    let url = format!("http://{metrics_addr}/metrics");
    let resp = reqwest::blocking::get(&url).expect("GET /metrics");
    assert!(resp.status().is_success(), "/metrics failed: {resp:?}");
    resp.text().expect("metrics body")
}

/// Run `portunus-server revoke <name>`. Returns the exit status.
pub fn revoke(data_dir: &Path, name: &str) -> std::process::ExitStatus {
    cmd_for("portunus-server")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("revoke")
        .arg(name)
        .status()
        .expect("run revoke")
}

/// Block (with a timeout) until `predicate` returns `Some(value)`.
pub fn wait_for<T>(timeout: Duration, mut predicate: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(v) = predicate() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

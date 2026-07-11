//! Shared harness for the 016 characterization suites.
//!
//! Spawns the real `portunus-server` binary against a fresh temp data dir
//! (real SQLite, loopback sockets — FR-001 forbids repository/network
//! mocks) and drives it through the `/v1` operator HTTP surface with
//! `reqwest`. Timing-sensitive control-stream scenarios use the in-process
//! gRPC client in [`control_client`].

#![allow(dead_code)]

pub mod control_client;

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Matches the e2e convention: `operator_token` in server.toml bootstraps a
/// `_legacy` superadmin so every helper request can authenticate.
pub const SUPER_TOKEN: &str = "characterization-super-token-016";

pub struct ServerHandle {
    pub child: Child,
    data_dir: Option<TempDir>,
    pub stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl ServerHandle {
    /// Latest value of `field` in the structured stderr event named
    /// `event_name` (tracing JSON layer puts both under `fields`).
    pub fn read_field(&self, event_name: &str, field: &str) -> Option<String> {
        let lines = self.stderr_lines.lock().unwrap();
        for line in lines.iter().rev() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(fields) = v.get("fields") else {
                continue;
            };
            if fields.get("event").and_then(|x| x.as_str()) == Some(event_name)
                && let Some(val) = fields.get(field).and_then(|x| x.as_str())
            {
                return Some(val.to_string());
            }
        }
        None
    }

    pub fn stderr_contains(&self, needle: &str) -> bool {
        let lines = self.stderr_lines.lock().unwrap();
        lines.iter().any(|l| l.contains(needle))
    }

    /// Wait for `server.listening`, returning `(grpc, operator_http)`.
    pub fn wait_listening(&self, timeout: Duration) -> (String, String) {
        wait_for(timeout, || {
            let grpc = self.read_field("server.listening", "grpc")?;
            let http = self.read_field("server.listening", "operator_http")?;
            Some((grpc, http))
        })
        .expect("server.listening within timeout")
    }

    pub fn data_path(&self) -> std::path::PathBuf {
        self.data_dir
            .as_ref()
            .expect("data dir live")
            .path()
            .to_path_buf()
    }

    /// Kill the process and hand back the data dir (restart / migration
    /// scenarios re-open it with [`spawn_server_on`]).
    pub fn shutdown(mut self) -> TempDir {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.data_dir.take().expect("data dir live")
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

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_portunus-server")
}

/// Spawn `portunus-server serve` on a fresh temp data dir with all three
/// listeners on `127.0.0.1:0`.
pub fn spawn_server(extra_toml: &str) -> ServerHandle {
    let data_dir = TempDir::new().expect("server data tempdir");
    let body = format!(
        "control_listen = \"127.0.0.1:0\"\n\
         operator_http_listen = \"127.0.0.1:0\"\n\
         metrics_listen = \"127.0.0.1:0\"\n\
         operator_token = \"{SUPER_TOKEN}\"\n\
         {extra_toml}\n",
    );
    std::fs::write(data_dir.path().join("server.toml"), body).expect("write server.toml");
    spawn_server_on(data_dir)
}

/// Spawn against an existing data dir (restart scenarios; the dir must
/// already carry a server.toml).
pub fn spawn_server_on(data_dir: TempDir) -> ServerHandle {
    let mut cmd = Command::new(server_bin());
    cmd.arg("--data-dir")
        .arg(data_dir.path())
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", "info");
    let mut child = cmd.spawn().expect("spawn portunus-server");
    let stderr = child.stderr.take().expect("server stderr piped");
    let stderr_lines = capture_stderr(stderr);
    ServerHandle {
        child,
        data_dir: Some(data_dir),
        stderr_lines,
    }
}

pub fn wait_for<T>(timeout: Duration, mut predicate: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(v) = predicate() {
            return Some(v);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Async poll-until (use inside `#[tokio::test]` bodies).
pub async fn wait_for_async<T, F, Fut>(timeout: Duration, mut predicate: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(v) = predicate().await {
            return Some(v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

// ---------------------------------------------------------------------------
// Operator HTTP helpers (async reqwest; superadmin bearer unless noted)
// ---------------------------------------------------------------------------

pub fn http() -> reqwest::Client {
    reqwest::Client::new()
}

fn bearer(req: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    req.header("Authorization", format!("Bearer {token}"))
}

async fn finish(resp: reqwest::Response) -> (reqwest::StatusCode, serde_json::Value) {
    let status = resp.status();
    let body = resp.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

pub async fn get_json(addr: &str, path: &str) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = bearer(http().get(format!("http://{addr}{path}")), SUPER_TOKEN)
        .send()
        .await
        .expect("GET");
    finish(resp).await
}

pub async fn post_json(
    addr: &str,
    path: &str,
    body: &serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    post_json_as(addr, path, body, SUPER_TOKEN).await
}

pub async fn post_json_as(
    addr: &str,
    path: &str,
    body: &serde_json::Value,
    token: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = bearer(http().post(format!("http://{addr}{path}")), token)
        .json(body)
        .send()
        .await
        .expect("POST");
    finish(resp).await
}

pub async fn put_json(
    addr: &str,
    path: &str,
    body: &serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = bearer(http().put(format!("http://{addr}{path}")), SUPER_TOKEN)
        .json(body)
        .send()
        .await
        .expect("PUT");
    finish(resp).await
}

pub async fn delete(addr: &str, path: &str) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = bearer(http().delete(format!("http://{addr}{path}")), SUPER_TOKEN)
        .send()
        .await
        .expect("DELETE");
    finish(resp).await
}

fn rule_body(
    client: &str,
    listen_port: u16,
    target: (&str, u16),
    ack_timeout_secs: Option<u64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "client": client,
        "listen_port": listen_port,
        "target_host": target.0,
        "target_port": target.1,
        "protocol": "tcp",
    });
    if let Some(secs) = ack_timeout_secs {
        body["ack_timeout_secs"] = serde_json::Value::Number(secs.into());
    }
    body
}

/// Push a single-target TCP rule as superadmin; returns `(status, body)`.
pub async fn push_rule(
    addr: &str,
    client: &str,
    listen_port: u16,
    target: (&str, u16),
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let body = rule_body(client, listen_port, target, ack_timeout_secs);
    post_json(addr, "/v1/rules", &body).await
}

/// Push authenticated by a session cookie (CSRF wants same-origin headers).
pub async fn push_rule_with_cookie(
    addr: &str,
    cookie: &str,
    client: &str,
    listen_port: u16,
    target: (&str, u16),
    ack_timeout_secs: Option<u64>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let body = rule_body(client, listen_port, target, ack_timeout_secs);
    let resp = http()
        .post(format!("http://{addr}/v1/rules"))
        .header("Cookie", cookie)
        .header("Origin", format!("http://{addr}"))
        .header("x-portunus-csrf", "1")
        .json(&body)
        .send()
        .await
        .expect("POST /v1/rules (cookie)");
    finish(resp).await
}

pub async fn list_rules(addr: &str) -> serde_json::Value {
    let (status, body) = get_json(addr, "/v1/rules").await;
    assert!(status.is_success(), "GET /v1/rules failed: {status}");
    body
}

/// State kind of `rule_id` from `GET /v1/rules` (`pending` / `active` /
/// `failed`), or `None` if the rule is absent. Wire shape is the
/// internally-tagged `RuleState`: `"state": {"kind": "..."}`.
pub async fn rule_state(addr: &str, rule_id: u64) -> Option<String> {
    let rules = list_rules(addr).await;
    rules.as_array()?.iter().find_map(|r| {
        (r["id"].as_u64() == Some(rule_id))
            .then(|| r["state"]["kind"].as_str().unwrap_or_default().to_string())
    })
}

pub async fn remove_rule(addr: &str, rule_id: u64) -> reqwest::StatusCode {
    let resp = bearer(
        http().delete(format!("http://{addr}/v1/rules/{rule_id}")),
        SUPER_TOKEN,
    )
    .send()
    .await
    .expect("DELETE /v1/rules/{id}");
    resp.status()
}

pub async fn rule_stats(addr: &str, rule_id: u64) -> Option<serde_json::Value> {
    let (status, body) = get_json(addr, &format!("/v1/rules/{rule_id}/stats")).await;
    if status == reqwest::StatusCode::NOT_FOUND {
        return None;
    }
    assert!(status.is_success(), "rule stats failed: {status}");
    Some(body)
}

pub async fn create_user(addr: &str, user_id: &str, password: &str) {
    let (status, body) = post_json(
        addr,
        "/v1/users",
        &serde_json::json!({
            "user_id": user_id,
            "display_name": user_id,
            "initial_password": password,
        }),
    )
    .await;
    assert!(status.is_success(), "create user failed: {status} {body}");
}

pub async fn delete_user(addr: &str, user_id: &str) -> (reqwest::StatusCode, serde_json::Value) {
    delete(addr, &format!("/v1/users/{user_id}")).await
}

/// Create a grant; returns the grant id.
pub async fn create_grant(
    addr: &str,
    user_id: &str,
    client_scope: &str,
    port_start: u16,
    port_end: u16,
) -> String {
    let (status, body) = post_json(
        addr,
        "/v1/grants",
        &serde_json::json!({
            "user_id": user_id,
            "client": client_scope,
            "listen_port_start": port_start,
            "listen_port_end": port_end,
            "protocols": ["tcp"],
        }),
    )
    .await;
    assert!(status.is_success(), "create grant failed: {status} {body}");
    body["grant_id"]
        .as_str()
        .unwrap_or_else(|| panic!("grant_id missing in {body}"))
        .to_string()
}

pub async fn delete_grant(addr: &str, grant_id: &str) -> (reqwest::StatusCode, serde_json::Value) {
    delete(addr, &format!("/v1/grants/{grant_id}")).await
}

/// Login as a local-password user; returns the session `Cookie` value.
pub async fn login_cookie(addr: &str, user_id: &str, password: &str) -> String {
    let resp = http()
        .post(format!("http://{addr}/v1/auth/login"))
        .header("Origin", format!("http://{addr}"))
        .json(&serde_json::json!({ "user_id": user_id, "password": password }))
        .send()
        .await
        .expect("POST /v1/auth/login");
    assert!(resp.status().is_success(), "login failed: {resp:?}");
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .expect("Set-Cookie on login")
        .to_str()
        .expect("cookie ascii")
        .to_string();
    set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

/// Create an enrollment and return its one-time `portunus://…` URI.
pub async fn create_enrollment_uri(addr: &str, name: &str) -> String {
    let (status, body) = post_json(
        addr,
        "/v1/client-enrollments",
        &serde_json::json!({ "name": name, "address": "127.0.0.1" }),
    )
    .await;
    assert!(status.is_success(), "enrollment failed: {status} {body}");
    let command = body["command"].as_str().expect("enrollment command");
    command
        .split_once('\'')
        .and_then(|(_, rest)| rest.rsplit_once('\'').map(|(uri, _)| uri.to_string()))
        .expect("extract enrollment URI")
}

pub async fn list_clients(addr: &str) -> serde_json::Value {
    let (status, body) = get_json(addr, "/v1/clients").await;
    assert!(status.is_success(), "GET /v1/clients failed: {status}");
    body
}

pub async fn client_id_for_name(addr: &str, name: &str) -> String {
    list_clients(addr)
        .await
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|c| c["client_name"].as_str() == Some(name))
                .and_then(|c| c["client_id"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("no client_id for {name}"))
}

// ---------------------------------------------------------------------------
// Migration fixture seam (T001; exercised fully by migration_roster.rs)
// ---------------------------------------------------------------------------

/// Build a populated data dir using the schema this binary currently
/// ships: two enrolled clients sharing a display name plus one revoked
/// client. Billing-only rows (client id with no token row) are injected by
/// the migration tests directly over rusqlite. Returns the dir after clean
/// shutdown so a migration test can reopen it.
pub struct FixtureSpec<'a> {
    pub duplicate_name: &'a str,
    pub revoked_name: &'a str,
}

pub async fn seed_fixture(spec: &FixtureSpec<'_>) -> TempDir {
    let server = spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    // Two clients sharing one display name + one to revoke.
    for _ in 0..2 {
        let uri = create_enrollment_uri(&addr, spec.duplicate_name).await;
        control_client::enroll(&grpc, &uri).await;
    }
    let uri = create_enrollment_uri(&addr, spec.revoked_name).await;
    control_client::enroll(&grpc, &uri).await;
    let revoked_id = client_id_for_name(&addr, spec.revoked_name).await;
    let (status, body) = post_json(
        &addr,
        &format!("/v1/clients/{revoked_id}/revoke"),
        &serde_json::Value::Null,
    )
    .await;
    assert!(status.is_success(), "revoke failed: {status} {body}");
    server.shutdown()
}

// ---------------------------------------------------------------------------
// Shared control-plane conveniences for the characterization suites
// ---------------------------------------------------------------------------

/// Enroll a fresh client and open its control stream. Returns
/// `(session, bearer_token, cert_pin)` — the pin allows reconnects.
pub async fn connect_client(
    grpc: &str,
    http_addr: &str,
    name: &str,
) -> (control_client::TestControlClient, String, String) {
    let uri = create_enrollment_uri(http_addr, name).await;
    let parsed = control_client::parse_enrollment_uri(&uri);
    let bundle = control_client::enroll(grpc, &uri).await;
    let session =
        control_client::TestControlClient::connect(grpc, &parsed.pin_sha256, &bundle.token).await;
    (session, bundle.token, parsed.pin_sha256)
}

/// Push a rule as superadmin and ack it ACTIVATED on `session`.
/// Returns the rule id once /v1 reports success.
pub async fn activate_rule(
    addr: &str,
    session: &mut control_client::TestControlClient,
    client: &str,
    listen_port: u16,
    target_port: u16,
) -> u64 {
    let addr_owned = addr.to_string();
    let client_owned = client.to_string();
    let push = tokio::spawn(async move {
        push_rule(
            &addr_owned,
            &client_owned,
            listen_port,
            ("127.0.0.1", target_port),
            Some(10),
        )
        .await
    });
    let update = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("rule update delivered");
    let rule_id = update.rule.as_ref().expect("rule body").rule_id;
    session
        .send_status(
            &update.request_id,
            rule_id,
            portunus_proto::v1::ActivationOutcome::Activated,
            "",
        )
        .await;
    let (status, body) = push.await.expect("push task");
    assert!(status.is_success(), "activate push failed: {status} {body}");
    rule_id
}

pub fn err_code(body: &serde_json::Value) -> String {
    body["error"]["code"]
        .as_str()
        .or_else(|| body["code"].as_str())
        .unwrap_or_default()
        .to_string()
}

//! 016 US4/US1 (T009 → T017) — process-level retirement convergence.
//!
//! DELTA(1) FLIPPED: a grant-revoke cascade now converges the REAL client
//! — the revoked-range listener closes within 5 s (SC-001) — exactly like
//! a manual delete. A second scenario covers the offline path: rules
//! retired while the client is disconnected are gone from server-restart
//! hydration and are never replayed on the client's later reconnect
//! (US1 AS3).

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

const SUPER: &str = common::TEST_OPERATOR_TOKEN;
const PW: &str = "correct horse battery staple";

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::new()
}

fn post(addr: &str, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let resp = http()
        .post(format!("http://{addr}{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .expect("POST");
    let st = resp.status();
    (st, resp.json().unwrap_or(Value::Null))
}

fn delete(addr: &str, path: &str) -> (StatusCode, Value) {
    let resp = http()
        .delete(format!("http://{addr}{path}"))
        .header("Authorization", format!("Bearer {SUPER}"))
        .send()
        .expect("DELETE");
    let st = resp.status();
    (st, resp.json().unwrap_or(Value::Null))
}

fn login_cookie(addr: &str, user: &str) -> String {
    let resp = http()
        .post(format!("http://{addr}/v1/auth/login"))
        .header("Origin", format!("http://{addr}"))
        .json(&json!({"user_id": user, "password": PW}))
        .send()
        .expect("login");
    assert!(resp.status().is_success(), "login: {resp:?}");
    resp.headers()
        .get("set-cookie")
        .expect("set-cookie")
        .to_str()
        .expect("ascii")
        .split(';')
        .next()
        .expect("pair")
        .to_string()
}

fn push_rule_cookie(
    addr: &str,
    cookie: &str,
    client: &str,
    listen_port: u16,
    target_port: u16,
) -> (StatusCode, Value) {
    let resp = http()
        .post(format!("http://{addr}/v1/rules"))
        .header("Cookie", cookie)
        .header("Origin", format!("http://{addr}"))
        .header("x-portunus-csrf", "1")
        .json(&json!({
            "client": client,
            "listen_port": listen_port,
            "target_host": "127.0.0.1",
            "target_port": target_port,
            "protocol": "tcp",
            "ack_timeout_secs": 10,
        }))
        .send()
        .expect("push");
    let st = resp.status();
    (st, resp.json().unwrap_or(Value::Null))
}

/// Echo server on an ephemeral port; returns the port.
fn spawn_echo_target() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo");
    let port = listener.local_addr().expect("addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            thread::spawn(move || {
                let mut buf = [0u8; 256];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 || s.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// True when `127.0.0.1:port` accepts and echoes one payload round-trip.
fn forwards(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    if s.write_all(b"ping-016").is_err() {
        return false;
    }
    let mut buf = [0u8; 8];
    s.read_exact(&mut buf).is_ok() && &buf == b"ping-016"
}

#[test]
fn cascade_and_manual_delete_both_converge_within_5s() {
    let server = common::spawn_server(&[]);
    let (_grpc, http_addr) = server
        .wait_listening(Duration::from_secs(20))
        .expect("server listening");

    // Real client, enrolled + connected.
    let bundle = common::provision_client_http(&http_addr, "edge-casc");
    let _client = common::spawn_client(&bundle, &[]);
    common::wait_for(Duration::from_secs(20), || {
        let clients = common::list_clients_http(&http_addr);
        clients
            .as_array()?
            .iter()
            .find(|c| c["client_name"].as_str() == Some("edge-casc"))
            .filter(|c| c["connected"].as_bool() == Some(true))
            .map(|_| ())
    })
    .expect("client connected");

    let echo_port = spawn_echo_target();

    // bob + grant + cookie push → rule active on a REAL listener.
    let (st, _) = post(
        &http_addr,
        "/v1/users",
        SUPER,
        json!({"user_id": "bob", "display_name": "Bob", "initial_password": PW}),
    );
    assert_eq!(st, StatusCode::CREATED);
    let (st, body) = post(
        &http_addr,
        "/v1/grants",
        SUPER,
        json!({
            "user_id": "bob",
            "client": "edge-casc",
            "listen_port_start": 45120,
            "listen_port_end": 45130,
            "protocols": ["tcp"],
        }),
    );
    assert_eq!(st, StatusCode::CREATED, "grant: {body}");
    let cookie = login_cookie(&http_addr, "bob");
    let (st, body) = push_rule_cookie(&http_addr, &cookie, "edge-casc", 45121, echo_port);
    assert!(st.is_success(), "push: {st} {body}");
    let rule_id = body["rule_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("rule id missing in push response: {body}"));
    assert!(
        common::wait_for(Duration::from_secs(10), || forwards(45121).then_some(())).is_some(),
        "rule forwards traffic once activated"
    );

    // Revoke bob's only grant → cascade reports the rule retired…
    let (st, grants) = {
        let resp = http()
            .get(format!("http://{http_addr}/v1/grants"))
            .header("Authorization", format!("Bearer {SUPER}"))
            .send()
            .expect("GET grants");
        let s = resp.status();
        (s, resp.json::<Value>().unwrap_or(Value::Null))
    };
    assert!(st.is_success());
    let gid = grants
        .as_array()
        .expect("array")
        .iter()
        .find(|g| g["user_id"].as_str() == Some("bob"))
        .and_then(|g| g["grant_id"].as_str())
        .expect("bob grant")
        .to_string();
    let (st, body) = delete(&http_addr, &format!("/v1/grants/{gid}"));
    assert!(st.is_success(), "revoke: {st} {body}");
    assert_eq!(body["removed_rule_ids"], json!([rule_id]), "{body}");

    // …and DELTA(1) flipped: the cascade converges the real client — the
    // revoked-range listener closes within the SC-001 5-second budget.
    assert!(
        common::wait_for(Duration::from_secs(5), || {
            (!forwards(45121)).then_some(())
        })
        .is_some(),
        "revoked-range listener must stop forwarding within 5 s (SC-001)"
    );

    // Contrast: a manually deleted superadmin rule converges the client
    // and the listener actually closes.
    let (st, body) = post(
        &http_addr,
        "/v1/rules",
        SUPER,
        json!({
            "client": "edge-casc",
            "listen_port": 45122,
            "target_host": "127.0.0.1",
            "target_port": echo_port,
            "protocol": "tcp",
            "ack_timeout_secs": 10,
        }),
    );
    assert!(st.is_success(), "super push: {st} {body}");
    let super_rule = body["rule_id"].as_u64().expect("rule id");
    assert!(
        common::wait_for(Duration::from_secs(10), || forwards(45122).then_some(())).is_some(),
        "second rule forwards"
    );
    let (st, _body) = delete(&http_addr, &format!("/v1/rules/{super_rule}"));
    assert!(st.is_success(), "manual delete");
    assert!(
        common::wait_for(Duration::from_secs(10), || {
            (!forwards(45122)).then_some(())
        })
        .is_some(),
        "manual delete converges the client (listener closes)"
    );
}

/// US1 AS3 + the restart-hydration case: rules retired while the client
/// is OFFLINE take no transport action, do not survive server-restart
/// hydration, and are never replayed when the client reconnects later —
/// while a still-authorized rule replays normally. The control port is
/// pinned so the client's credential bundle stays valid across the
/// server restart.
#[test]
fn offline_retirement_survives_restart_and_reconnect_replays_no_stale_rules() {
    let data_dir = common::fresh_tempdir("hydration server data");
    std::fs::write(
        data_dir.path().join("server.toml"),
        format!(
            "control_listen = \"127.0.0.1:46113\"\n\
             operator_http_listen = \"127.0.0.1:0\"\n\
             metrics_listen = \"127.0.0.1:0\"\n\
             operator_token = \"{SUPER}\"\n",
        ),
    )
    .expect("write server.toml");
    let mut server = common::spawn_server_in_dir(data_dir);
    let (_grpc, http_addr) = server
        .wait_listening(Duration::from_secs(20))
        .expect("server listening");

    let bundle = common::provision_client_http(&http_addr, "edge-hydra");
    let client = common::spawn_client(&bundle, &[]);
    common::wait_for(Duration::from_secs(20), || {
        let clients = common::list_clients_http(&http_addr);
        clients
            .as_array()?
            .iter()
            .find(|c| c["client_name"].as_str() == Some("edge-hydra"))
            .filter(|c| c["connected"].as_bool() == Some(true))
            .map(|_| ())
    })
    .expect("client connected");
    let echo_port = spawn_echo_target();

    // bob's rule (to be retired offline) + a superadmin rule (survivor).
    let (st, _) = post(
        &http_addr,
        "/v1/users",
        SUPER,
        json!({"user_id": "bob", "display_name": "Bob", "initial_password": PW}),
    );
    assert_eq!(st, StatusCode::CREATED);
    let (st, body) = post(
        &http_addr,
        "/v1/grants",
        SUPER,
        json!({
            "user_id": "bob",
            "client": "edge-hydra",
            "listen_port_start": 45140,
            "listen_port_end": 45150,
            "protocols": ["tcp"],
        }),
    );
    assert_eq!(st, StatusCode::CREATED, "grant: {body}");
    let cookie = login_cookie(&http_addr, "bob");
    let (st, body) = push_rule_cookie(&http_addr, &cookie, "edge-hydra", 45141, echo_port);
    assert!(st.is_success(), "bob push: {st} {body}");
    let bob_rule = body["rule_id"].as_u64().expect("bob rule id");
    let (st, body) = post(
        &http_addr,
        "/v1/rules",
        SUPER,
        json!({
            "client": "edge-hydra",
            "listen_port": 45142,
            "target_host": "127.0.0.1",
            "target_port": echo_port,
            "protocol": "tcp",
            "ack_timeout_secs": 10,
        }),
    );
    assert!(st.is_success(), "super push: {st} {body}");
    assert!(
        common::wait_for(Duration::from_secs(10), || {
            (forwards(45141) && forwards(45142)).then_some(())
        })
        .is_some(),
        "both rules forward before the client goes offline"
    );

    // Take the client offline, then retire bob's rule via grant revoke.
    drop(client);
    common::wait_for(Duration::from_secs(20), || {
        let clients = common::list_clients_http(&http_addr);
        clients
            .as_array()?
            .iter()
            .find(|c| c["client_name"].as_str() == Some("edge-hydra"))
            .filter(|c| c["connected"].as_bool() == Some(false))
            .map(|_| ())
    })
    .expect("server observed the disconnect");
    let resp = http()
        .get(format!("http://{http_addr}/v1/grants"))
        .header("Authorization", format!("Bearer {SUPER}"))
        .send()
        .expect("GET grants");
    let grants: Value = resp.json().unwrap_or(Value::Null);
    let gid = grants
        .as_array()
        .expect("array")
        .iter()
        .find(|g| g["user_id"].as_str() == Some("bob"))
        .and_then(|g| g["grant_id"].as_str())
        .expect("bob grant")
        .to_string();
    let (st, body) = delete(&http_addr, &format!("/v1/grants/{gid}"));
    assert!(st.is_success(), "offline revoke: {st} {body}");
    assert_eq!(body["removed_rule_ids"], json!([bob_rule]), "{body}");

    // Restart the server: hydration must not resurrect the retired rule.
    server.restart();
    let (_grpc, http_addr) = server
        .wait_listening(Duration::from_secs(20))
        .expect("server relistening");
    let rules = common::list_rules_http(&http_addr, None);
    assert!(
        rules
            .as_array()
            .expect("rules array")
            .iter()
            .all(|r| r["id"].as_u64() != Some(bob_rule)),
        "retired rule must not survive hydration: {rules}"
    );

    // Reconnect the client: the surviving rule replays, the retired one
    // never comes back.
    let _client2 = common::spawn_client(&bundle, &[]);
    assert!(
        common::wait_for(Duration::from_secs(30), || forwards(45142).then_some(())).is_some(),
        "surviving rule replays on reconnect"
    );
    // Give any (incorrect) stale replay a moment to surface, then assert
    // the revoked range stays closed.
    thread::sleep(Duration::from_secs(1));
    assert!(
        !forwards(45141),
        "US1 AS3: rule retired while offline must not be replayed on reconnect"
    );
}

//! 016 US4 (T009) — process-level characterization pin: a grant-revoke
//! cascade deletes the rule row but leaves the REAL client forwarding
//! (`DELTA(1)`), while a manual delete converges the client and the
//! listener actually closes. Flips in US1 (T017 turns the leak arm into
//! the ≤5 s convergence assertion of SC-001).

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
fn cascade_leaves_client_forwarding_but_manual_delete_converges() {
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

    // …but DELTA(1): the real client KEEPS FORWARDING on the revoked
    // range today (no removal command was sent). Post-016/T017 this pin
    // flips to: forwarding stops within 5 s.
    thread::sleep(Duration::from_secs(2));
    assert!(
        forwards(45121),
        "DELTA(1): revoked-range listener still forwards today (flips to converged ≤5 s)"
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

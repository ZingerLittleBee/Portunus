//! 016 US4 (T006) — characterization pins for deployment status handling.
//!
//! Pins CURRENT behavior. Lines tagged `DELTA(n)` are the assertions the
//! 016 slice intentionally flips (spec FR-015); each flip must land in the
//! same change as its implementation, rewritten test-first.
//!
//! Real server binary + real SQLite + in-process gRPC peer over loopback
//! TLS (FR-001). No mocks.

mod common;

use std::time::Duration;

use common::control_client::{self, TestControlClient};
use portunus_proto::v1::ActivationOutcome;

/// Enroll a fresh client and open its control stream. Returns the session,
/// the bearer token, and the server cert pin (for reconnects).
async fn connect_client(
    grpc: &str,
    http_addr: &str,
    name: &str,
) -> (TestControlClient, String, String) {
    let uri = common::create_enrollment_uri(http_addr, name).await;
    let parsed = control_client::parse_enrollment_uri(&uri);
    let bundle = control_client::enroll(grpc, &uri).await;
    let session = TestControlClient::connect(grpc, &parsed.pin_sha256, &bundle.token).await;
    (session, bundle.token, parsed.pin_sha256)
}

fn err_code(body: &serde_json::Value) -> String {
    body["error"]["code"]
        .as_str()
        .or_else(|| body["code"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// Baseline round-trip (also the Phase-2 harness checkpoint): push over
/// /v1, receive the RuleUpdate on the crafted peer, ack ACTIVATED, and the
/// rule lands Active. No delta — must stay green forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ack_roundtrip_activates() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = connect_client(&grpc, &http_addr, "status-rt").await;

    let addr = http_addr.clone();
    let push = tokio::spawn(async move {
        common::push_rule(&addr, "status-rt", 41001, ("127.0.0.1", 9101), Some(10)).await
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
            ActivationOutcome::Activated,
            "",
        )
        .await;
    let (status, body) = push.await.expect("push task");
    assert!(status.is_success(), "push should succeed: {status} {body}");
    assert_eq!(
        common::rule_state(&http_addr, rule_id).await.as_deref(),
        Some("active"),
        "acked rule must be Active"
    );
}

/// Ack timeout leaves the rule as durable Pending, and a LATE ack that
/// still belongs to the CURRENT attempt applies. Pinned as-is: ADR 0003
/// keeps both behaviors, so this test must survive the slice unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ack_timeout_keeps_pending_and_late_current_ack_applies() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = connect_client(&grpc, &http_addr, "status-late").await;

    let addr = http_addr.clone();
    let push = tokio::spawn(async move {
        common::push_rule(&addr, "status-late", 41002, ("127.0.0.1", 9102), Some(1)).await
    });
    let update = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("rule update delivered");
    let rule_id = update.rule.as_ref().expect("rule body").rule_id;
    let (status, body) = push.await.expect("push task");
    assert!(!status.is_success(), "un-acked push must not succeed");
    assert_eq!(err_code(&body), "ack_timeout", "body: {body}");
    assert_eq!(
        common::rule_state(&http_addr, rule_id).await.as_deref(),
        Some("pending"),
        "timed-out rule stays durable Pending"
    );

    // Late ack for the SAME (current) attempt still applies.
    session
        .send_status(
            &update.request_id,
            rule_id,
            ActivationOutcome::Activated,
            "",
        )
        .await;
    let http2 = http_addr.clone();
    common::wait_for_async(Duration::from_secs(5), move || {
        let http2 = http2.clone();
        async move {
            (common::rule_state(&http2, rule_id).await.as_deref() == Some("active")).then_some(())
        }
    })
    .await
    .expect("late current-attempt ack transitions Pending → Active");
}

/// DELTA(2) — stale-attempt status is APPLIED today.
///
/// A status frame carrying the request_id of a SUPERSEDED attempt (the
/// pre-reconnect push) is currently matched by rule_id + client_id only
/// (grpc/service.rs apply_unsolicited_rule_status) and mutates state.
/// Post-016 the persisted attempt fence must IGNORE it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_attempt_status_is_applied_today() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, token, pin) = connect_client(&grpc, &http_addr, "status-stale").await;

    // Attempt A: push, receive, let it time out (rule Pending).
    let addr = http_addr.clone();
    let push = tokio::spawn(async move {
        common::push_rule(&addr, "status-stale", 41003, ("127.0.0.1", 9103), Some(1)).await
    });
    let update_a = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("attempt A update");
    let rule_id = update_a.rule.as_ref().expect("rule body").rule_id;
    let (status, _body) = push.await.expect("push task");
    assert!(!status.is_success(), "attempt A must time out");

    // Reconnect. Today the Pending rule is NOT replayed (separate pin), so
    // no newer attempt exists — but the reconnect makes attempt A's session
    // stale, which is exactly what the post-016 fence keys on.
    session.close_outbound();
    drop(session);
    let mut session2 = TestControlClient::connect(&grpc, &pin, &token).await;

    // Send the SUPERSEDED attempt A request_id from the NEW session.
    session2
        .send_status(
            &update_a.request_id,
            rule_id,
            ActivationOutcome::Failed,
            "stale",
        )
        .await;
    let http2 = http_addr.clone();
    common::wait_for_async(Duration::from_secs(5), move || {
        let http2 = http2.clone();
        async move {
            (common::rule_state(&http2, rule_id).await.as_deref() == Some("failed")).then_some(())
        }
    })
    .await
    .expect("DELTA(2): stale-attempt status is applied today (flips to ignored)");
}

/// DELTA(3) — reconnect replay covers ACTIVE rules only today; a Pending
/// rule is silently skipped (grpc/service.rs replay_rules_for_client).
/// Post-016 Pending must replay under a fresh persisted attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_replays_active_only() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, token, pin) = connect_client(&grpc, &http_addr, "status-replay").await;

    // Rule 1 → Active.
    let addr = http_addr.clone();
    let push1 = tokio::spawn(async move {
        common::push_rule(&addr, "status-replay", 41004, ("127.0.0.1", 9104), Some(10)).await
    });
    let u1 = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("rule1 update");
    let rule1 = u1.rule.as_ref().expect("rule body").rule_id;
    session
        .send_status(&u1.request_id, rule1, ActivationOutcome::Activated, "")
        .await;
    assert!(push1.await.expect("push1").0.is_success());

    // Rule 2 → Pending (timeout, no ack).
    let addr = http_addr.clone();
    let push2 = tokio::spawn(async move {
        common::push_rule(&addr, "status-replay", 41005, ("127.0.0.1", 9105), Some(1)).await
    });
    let u2 = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("rule2 update");
    let rule2 = u2.rule.as_ref().expect("rule body").rule_id;
    assert!(!push2.await.expect("push2").0.is_success());
    assert_eq!(
        common::rule_state(&http_addr, rule2).await.as_deref(),
        Some("pending")
    );

    // Reconnect and collect every replayed RuleUpdate for a quiet window.
    session.close_outbound();
    drop(session);
    let mut session2 = TestControlClient::connect(&grpc, &pin, &token).await;
    let mut replayed = Vec::new();
    while let Some(u) = session2.next_rule_update(Duration::from_secs(3)).await {
        replayed.push(u.rule.as_ref().expect("rule body").rule_id);
    }
    assert!(
        replayed.contains(&rule1),
        "Active rule must replay, got {replayed:?}"
    );
    assert!(
        !replayed.contains(&rule2),
        "DELTA(3): Pending rule is NOT replayed today (flips to replayed); got {replayed:?}"
    );
}

/// DELTA(4) — today a push racing a torn-down stream has THREE outcomes:
/// pre-flight `client_not_connected` (no rule row), the send-failure arm
/// that DELETES the just-persisted rule (operator/cli.rs delete-on-send-
/// failure), or ack_timeout/ack_lost with the rule left Pending. The pin
/// asserts the observable disjunction; post-016 the delete arm disappears
/// (a created rule always survives as Pending).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_racing_stream_teardown_matches_known_arms() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = connect_client(&grpc, &http_addr, "status-teardown").await;

    // Tear the stream down and immediately push.
    session.close_outbound();
    drop(session);
    let (status, body) = common::push_rule(
        &http_addr,
        "status-teardown",
        41006,
        ("127.0.0.1", 9106),
        Some(1),
    )
    .await;
    assert!(!status.is_success(), "push into torn stream cannot succeed");
    let code = err_code(&body);
    assert!(
        code == "client_not_connected" || code == "ack_timeout",
        "unexpected error code {code}: {body}"
    );
    // Whatever arm was taken, list-rules reflects one of the two known
    // shapes: no row at all (pre-flight reject / DELTA(4) delete arm) or a
    // single Pending row (ack-lost arm). Post-016: a created rule is
    // always the Pending shape.
    let rules = common::list_rules(&http_addr).await;
    let rows: Vec<&serde_json::Value> = rules
        .as_array()
        .expect("array")
        .iter()
        .filter(|r| r["client_name"].as_str() == Some("status-teardown"))
        .collect();
    match rows.as_slice() {
        [] => {}
        [row] => assert_eq!(row["state"].as_str(), Some("pending"), "row: {row}"),
        more => panic!("unexpected rule rows: {more:?}"),
    }
}

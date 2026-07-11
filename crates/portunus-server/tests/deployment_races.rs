//! 016 US2 (T025) — race suites for deployment-attempt correlation.
//!
//! - SC-003: randomized delay/reorder of status reports across
//!   reconnects — no superseded report ever alters current rule state.
//! - US2 AS4 (T023): concurrent overlapping pushes to one client — at
//!   most one reserves the range, the loser leaves no partial state.
//! - Delta 5 (T024): the stats-ingestion gate rejects unknown-rule and
//!   wrong-client reports before any aggregator/cache write; no
//!   `_unknown`-owner fallback series is minted.
//!
//! Real server binary + real SQLite + loopback gRPC (FR-001). The
//! "randomness" is a seeded xorshift so runs are reproducible — the
//! no-flaky-tests rule outranks entropy.

mod common;

use std::time::Duration;

use common::control_client::{self, TestControlClient};
use portunus_proto::v1::ActivationOutcome;

/// Seeded xorshift64 — deterministic shuffle/delay source (`Math.random`
/// -grade quality is plenty; reproducibility is the point).
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = usize::try_from(self.next()).unwrap_or(0) % (i + 1);
            items.swap(i, j);
        }
    }
}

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

/// SC-003: build a chain of superseded attempts by reconnecting a client
/// whose rule stays Pending, then fire the stale attempts' status frames
/// in seeded-random order with seeded-random delays. Zero of them may
/// mutate state; the one current attempt must still apply afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn randomized_stale_status_reorder_never_mutates_state() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, token, pin) = connect_client(&grpc, &http_addr, "race-order").await;

    // Attempt A0: push, let it time out → durable Pending.
    let addr = http_addr.clone();
    let push = tokio::spawn(async move {
        common::push_rule(&addr, "race-order", 42001, ("127.0.0.1", 9201), Some(1)).await
    });
    let update0 = session
        .next_rule_update(Duration::from_secs(10))
        .await
        .expect("attempt A0 update");
    let rule_id = update0.rule.as_ref().expect("rule body").rule_id;
    assert!(!push.await.expect("push").0.is_success());

    // Three reconnects → three more superseded attempts (each replay
    // mints a fresh one; only the last is current).
    let mut attempts = vec![update0.request_id.clone()];
    for round in 0..3 {
        session.close_outbound();
        drop(session);
        session = TestControlClient::connect(&grpc, &pin, &token).await;
        let replay = session
            .next_rule_update(Duration::from_secs(10))
            .await
            .unwrap_or_else(|| panic!("replay update, round {round}"));
        assert_eq!(replay.rule.as_ref().expect("rule body").rule_id, rule_id);
        attempts.push(replay.request_id.clone());
    }
    let current = attempts.pop().expect("current attempt");
    for stale in &attempts {
        assert_ne!(stale, &current, "every attempt id must be unique");
    }

    // Fire every stale attempt with both outcomes, shuffled + delayed.
    let mut rng = XorShift(0x0016_AD5E_ED00_1CAF);
    let mut volleys: Vec<(String, ActivationOutcome)> = attempts
        .iter()
        .flat_map(|a| {
            [
                (a.clone(), ActivationOutcome::Failed),
                (a.clone(), ActivationOutcome::Activated),
            ]
        })
        .collect();
    rng.shuffle(&mut volleys);
    for (attempt, outcome) in &volleys {
        tokio::time::sleep(Duration::from_millis(rng.next() % 40)).await;
        session
            .send_status(attempt, rule_id, *outcome, "superseded")
            .await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        common::rule_state(&http_addr, rule_id).await.as_deref(),
        Some("pending"),
        "SC-003: superseded status frames must never alter state"
    );

    // The current attempt still applies…
    session
        .send_status(&current, rule_id, ActivationOutcome::Activated, "")
        .await;
    let http2 = http_addr.clone();
    common::wait_for_async(Duration::from_secs(5), move || {
        let http2 = http2.clone();
        async move {
            (common::rule_state(&http2, rule_id).await.as_deref() == Some("active")).then_some(())
        }
    })
    .await
    .expect("current attempt must still apply");

    // …and a final stale volley cannot knock the rule back off Active.
    rng.shuffle(&mut volleys);
    for (attempt, outcome) in &volleys {
        session
            .send_status(attempt, rule_id, *outcome, "superseded")
            .await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        common::rule_state(&http_addr, rule_id).await.as_deref(),
        Some("active"),
        "stale frames after activation must be ignored too"
    );
}

/// US2 AS4 (T023): two concurrent pushes for the SAME listen port on one
/// client — exactly one reserves it; the loser is rejected with
/// `port_in_use` and leaves no partial state (one rule row total,
/// in-memory and durable agreeing).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_overlapping_pushes_reserve_at_most_once() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = connect_client(&grpc, &http_addr, "race-overlap").await;

    let addr_a = http_addr.clone();
    let push_a = tokio::spawn(async move {
        common::push_rule(&addr_a, "race-overlap", 42010, ("127.0.0.1", 9210), Some(5)).await
    });
    let addr_b = http_addr.clone();
    let push_b = tokio::spawn(async move {
        common::push_rule(&addr_b, "race-overlap", 42010, ("127.0.0.1", 9211), Some(5)).await
    });

    // Ack every update the winner's push delivers (the loser never
    // reaches the wire).
    let acker = tokio::spawn(async move {
        while let Some(update) = session.next_rule_update(Duration::from_secs(3)).await {
            let rule_id = update.rule.as_ref().expect("rule body").rule_id;
            session
                .send_status(
                    &update.request_id,
                    rule_id,
                    ActivationOutcome::Activated,
                    "",
                )
                .await;
        }
        session
    });

    let (status_a, body_a) = push_a.await.expect("push A");
    let (status_b, body_b) = push_b.await.expect("push B");
    let _session = acker.await.expect("acker");

    let winners = usize::from(status_a.is_success()) + usize::from(status_b.is_success());
    assert_eq!(
        winners, 1,
        "exactly one push must win: A={status_a} {body_a} B={status_b} {body_b}"
    );
    let loser_code = if status_a.is_success() {
        common::err_code(&body_b)
    } else {
        common::err_code(&body_a)
    };
    assert_eq!(loser_code, "port_in_use");

    // No partial state: exactly one rule row for the client, Active.
    let rules = common::list_rules(&http_addr).await;
    let rows: Vec<&serde_json::Value> = rules
        .as_array()
        .expect("array")
        .iter()
        .filter(|r| r["client_name"].as_str() == Some("race-overlap"))
        .collect();
    assert_eq!(rows.len(), 1, "loser must leave no rule row: {rows:?}");
    // The winner's push returned success, so its ack already applied.
    assert_eq!(rows[0]["state"]["kind"].as_str(), Some("active"));
}

/// Delta 5 (T024): the stats-ingestion gate. Reports for an unknown rule
/// or from the wrong client are dropped before any cache/aggregator
/// write — no stats row appears, no `_unknown` owner series is minted,
/// and legitimate reports keep flowing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stats_gate_rejects_unknown_rule_and_wrong_client() {
    let server = common::spawn_server("");
    let (grpc, http_addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session_a, _ta, _pa) = connect_client(&grpc, &http_addr, "race-stats-a").await;
    let (mut session_b, _tb, _pb) = connect_client(&grpc, &http_addr, "race-stats-b").await;

    // One Active rule on client A.
    let rule_id =
        common::activate_rule(&http_addr, &mut session_a, "race-stats-a", 42050, 9250).await;

    // Legitimate report lands.
    session_a.send_stats(rule_id, 1_000, 2_000).await;
    let http2 = http_addr.clone();
    common::wait_for_async(Duration::from_secs(5), move || {
        let http2 = http2.clone();
        async move {
            let stats = common::rule_stats(&http2, rule_id).await?;
            (stats["bytes_in"].as_u64() == Some(1_000)).then_some(())
        }
    })
    .await
    .expect("legitimate stats report must land");

    // Unknown rule id: dropped, no derived row appears.
    session_a.send_stats(999_999, 7_777, 8_888).await;
    // Wrong client: B reports against A's rule — dropped.
    session_b.send_stats(rule_id, 500_000, 500_000).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(
        common::rule_stats(&http_addr, 999_999).await.is_none(),
        "unknown-rule report must not create a stats row"
    );
    let stats = common::rule_stats(&http_addr, rule_id)
        .await
        .expect("real rule stats");
    assert_eq!(
        stats["bytes_in"].as_u64(),
        Some(1_000),
        "wrong-client report must not touch the real rule's counters"
    );

    // FR-015: the attempt fence is internal — the frozen /v1 rule shape
    // must NOT grow a `current_attempt_id` field (this rule has one).
    let rules = common::list_rules(&http_addr).await;
    let row = rules
        .as_array()
        .expect("array")
        .iter()
        .find(|r| r["id"].as_u64() == Some(rule_id))
        .expect("rule row");
    assert!(
        row.get("current_attempt_id").is_none(),
        "attempt id leaked into /v1/rules: {row}"
    );

    // No `_unknown` fallback series in the Prometheus exposition.
    let metrics_body = common::http()
        .get(format!("http://{http_addr}/metrics"))
        .send()
        .await
        .expect("GET /metrics")
        .text()
        .await
        .expect("metrics body");
    assert!(
        !metrics_body.contains("_unknown"),
        "no `_unknown` owner series may be minted (delta 5)"
    );
}

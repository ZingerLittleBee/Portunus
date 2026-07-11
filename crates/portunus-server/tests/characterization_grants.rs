//! 016 US4 (T007) — characterization pins for grant-authorization
//! outcomes: which rules survive a cascade, range reuse after a cascade,
//! and the concurrent push/revoke race envelope.
//!
//! FR-006 requires these OUTCOMES to be preserved by the 016 slice; the
//! DELTA(1)/(6) side-effects are asserted in characterization_retirement.rs,
//! and the concurrent-push leak arm is closed by US1 (see the race test).

mod common;

use std::time::Duration;

use common::control_client::TestControlClient;

const PW: &str = "correct horse battery staple";

async fn push_as(
    addr: &str,
    cookie: &str,
    session: &mut TestControlClient,
    client: &str,
    port: u16,
) -> (reqwest::StatusCode, serde_json::Value, Option<u64>) {
    let addr_owned = addr.to_string();
    let cookie_owned = cookie.to_string();
    let client_owned = client.to_string();
    let push = tokio::spawn(async move {
        common::push_rule_with_cookie(
            &addr_owned,
            &cookie_owned,
            &client_owned,
            port,
            ("127.0.0.1", 9301),
            Some(10),
        )
        .await
    });
    let update = session.next_rule_update(Duration::from_secs(10)).await;
    let rule_id = update
        .as_ref()
        .map(|u| u.rule.as_ref().expect("rule").rule_id);
    if let Some(u) = update {
        session
            .send_status(
                &u.request_id,
                rule_id.expect("id"),
                portunus_proto::v1::ActivationOutcome::Activated,
                "",
            )
            .await;
    }
    let (status, body) = push.await.expect("push task");
    (status, body, rule_id)
}

/// A rule covered by TWO grants survives revocation of one and dies with
/// the second — the cascade retires exactly the rules no longer covered by
/// any remaining grant (FR-006 outcome parity).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cascade_retires_exactly_uncovered_rules() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _t, _p) = common::connect_client(&grpc, &addr, "grants-cover").await;

    common::create_user(&addr, "bob", PW).await;
    let g1 = common::create_grant(&addr, "bob", "grants-cover", 43000, 43005).await;
    let g2 = common::create_grant(&addr, "bob", "grants-cover", 43003, 43010).await;
    let cookie = common::login_cookie(&addr, "bob", PW).await;

    // 43004 is inside BOTH grants.
    let (status, body, rule) = push_as(&addr, &cookie, &mut session, "grants-cover", 43004).await;
    assert!(status.is_success(), "covered push failed: {status} {body}");
    let rule = rule.expect("rule id");

    // Revoke g1: rule still covered by g2 → survives.
    let (status, body) = common::delete_grant(&addr, &g1).await;
    assert!(status.is_success());
    assert_eq!(body["removed_rule_ids"], serde_json::json!([]), "{body}");
    assert_eq!(
        common::rule_state(&addr, rule).await.as_deref(),
        Some("active"),
        "doubly-covered rule survives one revocation"
    );

    // Revoke g2: no remaining coverage → retired.
    let (status, body) = common::delete_grant(&addr, &g2).await;
    assert!(status.is_success());
    assert_eq!(
        body["removed_rule_ids"],
        serde_json::json!([rule]),
        "{body}"
    );
    assert_eq!(common::rule_state(&addr, rule).await, None);
}

/// Superadmin-owned rules are exempt from grant checks and MUST survive a
/// user's grant cascade untouched (the current cascade re-checks only the
/// grant-owner's rules — outcome preserved by FR-006).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superadmin_rules_survive_user_grant_cascade() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _t, _p) = common::connect_client(&grpc, &addr, "grants-super").await;

    // Superadmin rule outside any grant.
    let super_rule = common::activate_rule(&addr, &mut session, "grants-super", 43100, 9301).await;

    common::create_user(&addr, "bob", PW).await;
    let gid = common::create_grant(&addr, "bob", "grants-super", 43110, 43120).await;
    let cookie = common::login_cookie(&addr, "bob", PW).await;
    let (status, body, bob_rule) =
        push_as(&addr, &cookie, &mut session, "grants-super", 43111).await;
    assert!(status.is_success(), "bob push failed: {status} {body}");

    let (status, body) = common::delete_grant(&addr, &gid).await;
    assert!(status.is_success());
    assert_eq!(
        body["removed_rule_ids"],
        serde_json::json!([bob_rule.expect("bob rule")]),
        "{body}"
    );
    assert_eq!(
        common::rule_state(&addr, super_rule).await.as_deref(),
        Some("active"),
        "superadmin rule untouched by bob's cascade"
    );
}

/// After a cascade frees a listen range, a fresh push to that range
/// succeeds — the in-memory overlap reservation is released today (this
/// pin guards FR-005's ordering requirement through the refactor).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cascade_frees_range_for_reuse() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _t, _p) = common::connect_client(&grpc, &addr, "grants-reuse").await;

    common::create_user(&addr, "bob", PW).await;
    let gid = common::create_grant(&addr, "bob", "grants-reuse", 43200, 43210).await;
    let cookie = common::login_cookie(&addr, "bob", PW).await;
    let (status, body, rule) = push_as(&addr, &cookie, &mut session, "grants-reuse", 43205).await;
    assert!(status.is_success(), "bob push failed: {status} {body}");
    let rule = rule.expect("rule id");

    let (status, _body) = common::delete_grant(&addr, &gid).await;
    assert!(status.is_success());

    // The cascade now converges the client (016 delta 1): consume the
    // REMOVE and confirm it like the real client would.
    let update = session
        .next_rule_update(Duration::from_secs(5))
        .await
        .expect("cascade REMOVE");
    assert_eq!(update.rule.as_ref().map(|r| r.rule_id), Some(rule));
    session
        .send_status(
            &update.request_id,
            rule,
            portunus_proto::v1::ActivationOutcome::Removed,
            "",
        )
        .await;

    // Same port immediately reusable by superadmin.
    let reused = common::activate_rule(&addr, &mut session, "grants-reuse", 43205, 9301).await;
    assert!(reused > 0);
}

/// Race envelope, leak arm CLOSED (016 US1): pushes fired concurrently
/// with the revoke may be rejected or accepted, but once both operations
/// settle no rule owned by bob survives — the push path re-validates
/// authorization after persisting, and the cascade re-computes its delete
/// set after commit, so neither interleaving can leave an uncovered rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_push_and_revoke_stay_within_known_arms() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _t, _p) = common::connect_client(&grpc, &addr, "grants-race").await;

    common::create_user(&addr, "bob", PW).await;
    let gid = common::create_grant(&addr, "bob", "grants-race", 43300, 43400).await;
    let cookie = common::login_cookie(&addr, "bob", PW).await;

    // Fire the revoke concurrently with a push (ack loop keeps acking
    // whatever arrives so the push can complete either way).
    let addr2 = addr.clone();
    let cookie2 = cookie.clone();
    let push = tokio::spawn(async move {
        common::push_rule_with_cookie(
            &addr2,
            &cookie2,
            "grants-race",
            43305,
            ("127.0.0.1", 9301),
            Some(3),
        )
        .await
    });
    let addr3 = addr.clone();
    let revoke = tokio::spawn(async move { common::delete_grant(&addr3, &gid).await });
    // Ack anything the client receives while the race runs.
    let ack_window = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < ack_window {
        let remaining = ack_window - tokio::time::Instant::now();
        match session.next_rule_update(remaining).await {
            Some(u) if u.rule.is_some() => {
                let id = u.rule.as_ref().expect("rule").rule_id;
                session
                    .send_status(
                        &u.request_id,
                        id,
                        portunus_proto::v1::ActivationOutcome::Activated,
                        "",
                    )
                    .await;
            }
            _ => break,
        }
    }
    let (push_status, push_body) = push.await.expect("push settled");
    let (revoke_status, _revoke_body) = revoke.await.expect("revoke settled");
    assert!(revoke_status.is_success(), "revoke must succeed");

    // Whichever arm the race took — push rejected, or accepted and then
    // cascaded away — no bob-owned rule may survive once both settle.
    // A short poll absorbs the cascade's asynchronous convergence tail.
    let settled = common::wait_for_async(Duration::from_secs(5), || async {
        let bob_rules: Vec<u64> = common::list_rules(&addr)
            .await
            .as_array()
            .expect("array")
            .iter()
            .filter(|r| r["owner_user_id"].as_str() == Some("bob"))
            .filter_map(|r| r["id"].as_u64())
            .collect();
        bob_rules.is_empty().then_some(())
    })
    .await;
    assert!(
        settled.is_some(),
        "leak arm must be closed: no bob-owned rule may survive the revoke; \
         push was {push_status} {push_body}"
    );
}

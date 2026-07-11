//! 016 US4/US1 (T005 → T016) — the three Rule-retirement paths.
//!
//! DELTA(1) and DELTA(6) are FLIPPED here (spec FR-015): every path —
//! manual delete, grant-revoke cascade, user-delete cascade — now runs the
//! shared fail-closed retirement operation, so all three converge the
//! connected client with a REMOVE and leave zero residual state (SC-002).
//! The shared postcondition helper IS the three-path parity instrument.

mod common;

use std::time::Duration;

use common::control_client::TestControlClient;
use portunus_proto::v1::{ActivationOutcome, RuleAction};

const BOB_PASSWORD: &str = "correct horse battery staple";

/// Create user bob + a grant on `client_scope`, log in, and push an
/// ACTIVATED rule owned by bob. Returns (rule_id, cookie).
async fn bob_rule(
    addr: &str,
    session: &mut TestControlClient,
    client: &str,
    port: u16,
) -> (u64, String) {
    common::create_user(addr, "bob", BOB_PASSWORD).await;
    common::create_grant(addr, "bob", client, port, port + 10).await;
    let cookie = common::login_cookie(addr, "bob", BOB_PASSWORD).await;
    let addr_owned = addr.to_string();
    let cookie_owned = cookie.clone();
    let client_owned = client.to_string();
    let push = tokio::spawn(async move {
        common::push_rule_with_cookie(
            &addr_owned,
            &cookie_owned,
            &client_owned,
            port,
            ("127.0.0.1", 9201),
            Some(10),
        )
        .await
    });
    let Some(update) = session.next_rule_update(Duration::from_secs(10)).await else {
        let (status, body) = push.await.expect("push task");
        panic!("no rule update; push result: {status} {body}");
    };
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
    assert!(status.is_success(), "bob push failed: {status} {body}");
    (rule_id, cookie)
}

/// Expect the next `RuleUpdate` to be a REMOVE for `rule_id` and echo the
/// Removed confirmation the way the real client does (retire waits for a
/// confirmed delivery or disconnects the exact session, FR-004).
async fn expect_remove_and_confirm(session: &mut TestControlClient, rule_id: u64) {
    let update = session
        .next_rule_update(Duration::from_secs(5))
        .await
        .expect("REMOVE update delivered (DELTA(1) flipped)");
    assert_eq!(
        update.rule.as_ref().map(|r| r.rule_id),
        Some(rule_id),
        "REMOVE addresses the retired rule"
    );
    assert_eq!(
        update.action,
        RuleAction::Remove as i32,
        "update must be a REMOVE"
    );
    session
        .send_status(&update.request_id, rule_id, ActivationOutcome::Removed, "")
        .await;
}

/// SC-002 parity postconditions, identical across all three paths: no rule
/// row, no cached stats, no owner-cap envelope, and the freed range is
/// immediately reusable on the same session.
async fn assert_zero_residual(
    addr: &str,
    session: &mut TestControlClient,
    client: &str,
    rule_id: u64,
    client_id: &str,
    owner: &str,
    port: u16,
) {
    assert_eq!(
        common::rule_state(addr, rule_id).await,
        None,
        "rule row gone"
    );
    assert!(
        common::rule_stats(addr, rule_id).await.is_none(),
        "DELTA(6) flipped: cached stats dropped by every retirement path"
    );
    let (status, _body) = common::get_json(
        addr,
        &format!("/v1/clients/{client_id}/owners/{owner}/rate-limit"),
    )
    .await;
    assert_eq!(
        status,
        reqwest::StatusCode::NOT_FOUND,
        "owner-cap envelope swept with the owner's last rule"
    );
    let reused = common::activate_rule(addr, session, client, port, 9201).await;
    assert_ne!(reused, rule_id, "freed range reusable under a new rule id");
}

/// Install an owner-cap envelope for (client, bob) so the sweep is
/// observable. Requires the connected session to have reported a >= 0.11
/// client_version (the crafted peer sends this crate's version).
async fn put_bob_cap(addr: &str, client_id: &str) {
    let (status, body) = common::put_json(
        addr,
        &format!("/v1/clients/{client_id}/owners/bob/rate-limit"),
        &serde_json::json!({ "bandwidth_in_bps": 1_048_576 }),
    )
    .await;
    assert!(status.is_success(), "put owner cap failed: {status} {body}");
}

/// Manual delete keeps its full-cleanup contract: client gets REMOVE, the
/// stats cache entry is dropped, the freed range is immediately reusable,
/// and a second DELETE is 404 (FR-015 pins the 404 explicitly; FR-016 maps
/// already-retired onto it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_delete_cleans_up_notifies_and_404s_when_absent() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-manual").await;
    let rule_id = common::activate_rule(&addr, &mut session, "ret-manual", 42001, 9201).await;

    // Populate the stats cache so cleanup is observable.
    session.send_stats(rule_id, 1024, 2048).await;
    common::wait_for_async(Duration::from_secs(5), || async {
        common::rule_stats(&addr, rule_id).await.map(|_| ())
    })
    .await
    .expect("stats cached");

    let status = common::remove_rule(&addr, rule_id).await;
    assert!(status.is_success(), "manual delete failed: {status}");
    expect_remove_and_confirm(&mut session, rule_id).await;

    // Stats cache entry dropped; rule gone; range free again; 404 contract.
    assert!(
        common::rule_stats(&addr, rule_id).await.is_none(),
        "manual path drops cached stats"
    );
    assert_eq!(common::rule_state(&addr, rule_id).await, None);
    let rule2 = common::activate_rule(&addr, &mut session, "ret-manual", 42001, 9201).await;
    assert_ne!(rule2, rule_id, "freed range reusable under a new rule id");
    let second = common::remove_rule(&addr, rule2).await;
    assert!(second.is_success());
    expect_remove_and_confirm(&mut session, rule2).await;
    let absent = common::remove_rule(&addr, rule2).await;
    assert_eq!(
        absent,
        reqwest::StatusCode::NOT_FOUND,
        "deleting an absent rule keeps the 404 contract"
    );
}

/// DELTA(1)+(6) FLIPPED — the grant-revoke cascade converges the connected
/// client (REMOVE delivered) and clears derived state exactly like the
/// manual path (US1 AS1, SC-002).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_revoke_cascade_converges_client_and_clears_state() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-grant").await;
    let (rule_id, _cookie) = bob_rule(&addr, &mut session, "ret-grant", 42020).await;
    let client_id = common::client_id_for_name(&addr, "ret-grant").await;
    put_bob_cap(&addr, &client_id).await;

    session.send_stats(rule_id, 512, 512).await;
    common::wait_for_async(Duration::from_secs(5), || async {
        common::rule_stats(&addr, rule_id).await.map(|_| ())
    })
    .await
    .expect("stats cached");

    // Bob has exactly one grant; find and revoke it.
    let (status, grants) = common::get_json(&addr, "/v1/grants").await;
    assert!(status.is_success());
    let gid = grants
        .as_array()
        .expect("grants array")
        .iter()
        .find(|g| g["user_id"].as_str() == Some("bob"))
        .and_then(|g| g["grant_id"].as_str())
        .expect("bob's grant id")
        .to_string();
    let (status, body) = common::delete_grant(&addr, &gid).await;
    assert!(status.is_success(), "revoke failed: {status} {body}");
    assert_eq!(
        body["removed_rule_ids"],
        serde_json::json!([rule_id]),
        "cascade reports the retired rule"
    );

    expect_remove_and_confirm(&mut session, rule_id).await;
    assert_zero_residual(
        &addr,
        &mut session,
        "ret-grant",
        rule_id,
        &client_id,
        "bob",
        42020,
    )
    .await;
}

/// DELTA(1)+(6) FLIPPED — the user-delete cascade converges the client and
/// clears derived state through the same shared retirement operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_delete_cascade_converges_client_and_clears_state() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-user").await;
    let (rule_id, _cookie) = bob_rule(&addr, &mut session, "ret-user", 42040).await;
    let client_id = common::client_id_for_name(&addr, "ret-user").await;
    put_bob_cap(&addr, &client_id).await;

    session.send_stats(rule_id, 256, 256).await;
    common::wait_for_async(Duration::from_secs(5), || async {
        common::rule_stats(&addr, rule_id).await.map(|_| ())
    })
    .await
    .expect("stats cached");

    let (status, body) = common::delete_user(&addr, "bob").await;
    assert!(status.is_success(), "delete user failed: {status} {body}");

    expect_remove_and_confirm(&mut session, rule_id).await;
    assert_zero_residual(
        &addr,
        &mut session,
        "ret-user",
        rule_id,
        &client_id,
        "bob",
        42040,
    )
    .await;
}

/// SC-002 parity via the manual path on a bob-owned rule: manual deletion
/// of the owner's last rule leaves the identical zero-residual
/// postconditions the two cascade tests assert — including the owner-cap
/// sweep that DELTA(6) adds to the manual path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_delete_matches_cascade_postconditions() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-parity").await;
    let (rule_id, _cookie) = bob_rule(&addr, &mut session, "ret-parity", 42060).await;
    let client_id = common::client_id_for_name(&addr, "ret-parity").await;
    put_bob_cap(&addr, &client_id).await;

    session.send_stats(rule_id, 128, 128).await;
    common::wait_for_async(Duration::from_secs(5), || async {
        common::rule_stats(&addr, rule_id).await.map(|_| ())
    })
    .await
    .expect("stats cached");

    let status = common::remove_rule(&addr, rule_id).await;
    assert!(status.is_success(), "manual delete failed: {status}");
    expect_remove_and_confirm(&mut session, rule_id).await;
    assert_zero_residual(
        &addr,
        &mut session,
        "ret-parity",
        rule_id,
        &client_id,
        "bob",
        42060,
    )
    .await;
}

//! 016 US4 (T005) — characterization pins for the three Rule-retirement
//! paths: manual delete, grant-revoke cascade, user-delete cascade.
//!
//! Pins CURRENT behavior. `DELTA(1)` = cascades do not converge connected
//! clients today; `DELTA(6)` = only the manual path clears cached stats
//! today. Both flip in US1 (spec FR-015), rewritten test-first.

mod common;

use std::time::Duration;

use common::control_client::TestControlClient;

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
            portunus_proto::v1::ActivationOutcome::Activated,
            "",
        )
        .await;
    let (status, body) = push.await.expect("push task");
    assert!(status.is_success(), "bob push failed: {status} {body}");
    (rule_id, cookie)
}

/// Manual delete is the full-cleanup path today: client gets REMOVE, the
/// stats cache entry is dropped, the freed range is immediately reusable,
/// and a second DELETE is 404. All of this must survive 016 unchanged
/// (FR-015 pins the 404 contract explicitly).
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

    // Client is converged with a REMOVE update.
    let update = session
        .next_rule_update(Duration::from_secs(5))
        .await
        .expect("REMOVE update delivered");
    assert_eq!(
        update.rule.as_ref().map(|r| r.rule_id),
        Some(rule_id),
        "REMOVE addresses the deleted rule"
    );

    // Stats cache entry dropped; rule gone; range free again; 404 contract.
    assert!(
        common::rule_stats(&addr, rule_id).await.is_none(),
        "manual path drops cached stats today"
    );
    assert_eq!(common::rule_state(&addr, rule_id).await, None);
    let rule2 = common::activate_rule(&addr, &mut session, "ret-manual", 42001, 9201).await;
    assert_ne!(rule2, rule_id, "freed range reusable under a new rule id");
    let second = common::remove_rule(&addr, rule2).await;
    assert!(second.is_success());
    let absent = common::remove_rule(&addr, rule2).await;
    assert_eq!(
        absent,
        reqwest::StatusCode::NOT_FOUND,
        "deleting an absent rule keeps the 404 contract"
    );
}

/// DELTA(1)+(6) — grant-revoke cascade is store-only today: the rule row
/// disappears but the connected client receives NO removal command and the
/// cached stats survive. Post-016 the cascade converges the client and
/// clears derived state exactly like the manual path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_revoke_cascade_is_store_only_today() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-grant").await;
    let (rule_id, _cookie) = bob_rule(&addr, &mut session, "ret-grant", 42020).await;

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

    // Rule row is gone…
    assert_eq!(common::rule_state(&addr, rule_id).await, None);
    // …but DELTA(1): the connected client is NOT converged today.
    assert!(
        session
            .next_rule_update(Duration::from_secs(2))
            .await
            .is_none(),
        "DELTA(1): cascade sends no REMOVE today (flips to converged)"
    );
    // …and DELTA(6): cached stats survive the cascade today.
    assert!(
        common::rule_stats(&addr, rule_id).await.is_some(),
        "DELTA(6): cascade leaves cached stats today (flips to dropped)"
    );
}

/// DELTA(1)+(6) — user-delete cascade has the same store-only shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_delete_cascade_is_store_only_today() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, _token, _pin) = common::connect_client(&grpc, &addr, "ret-user").await;
    let (rule_id, _cookie) = bob_rule(&addr, &mut session, "ret-user", 42040).await;

    session.send_stats(rule_id, 256, 256).await;
    common::wait_for_async(Duration::from_secs(5), || async {
        common::rule_stats(&addr, rule_id).await.map(|_| ())
    })
    .await
    .expect("stats cached");

    let (status, body) = common::delete_user(&addr, "bob").await;
    assert!(status.is_success(), "delete user failed: {status} {body}");

    assert_eq!(common::rule_state(&addr, rule_id).await, None);
    assert!(
        session
            .next_rule_update(Duration::from_secs(2))
            .await
            .is_none(),
        "DELTA(1): user-delete cascade sends no REMOVE today (flips to converged)"
    );
    assert!(
        common::rule_stats(&addr, rule_id).await.is_some(),
        "DELTA(6): user-delete cascade leaves cached stats today (flips to dropped)"
    );
}

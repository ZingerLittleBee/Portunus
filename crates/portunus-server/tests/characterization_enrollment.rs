//! 016 US4 (T008) — characterization pins for enrollment redemption and
//! rotation recovery.
//!
//! Pins the CURRENT break-at-redeem model that FR-017 must preserve
//! observably while re-plumbing storage onto the roster/credential split:
//! redeem overwrites the working token inside the redeem transaction and
//! drops the live session before the new bundle ever connects. The
//! staged-activation redesign (Pending → promote) is a LATER slice; none
//! of these pins carries a 016 DELTA marker, but they anchor SC-004's
//! "behavior-preserving" claim for the schema cutover.

mod common;

use std::time::Duration;

use common::control_client::{self, TestControlClient};

/// Rotation redeem invalidates the old bearer immediately (before the new
/// one ever connects) and disconnects the live session: break-at-redeem.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_redeem_breaks_old_credential_immediately() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let (mut session, old_token, pin) = common::connect_client(&grpc, &addr, "enr-rot").await;
    let client_id = common::client_id_for_name(&addr, "enr-rot").await;

    // Issue a rotation enrollment for the existing client and redeem it.
    let (status, body) = common::post_json(
        &addr,
        &format!("/v1/clients/{client_id}/enrollment"),
        &serde_json::json!({ "ttl_secs": 300 }),
    )
    .await;
    assert!(
        status.is_success(),
        "rotation issue failed: {status} {body}"
    );
    let command = body["command"].as_str().expect("command");
    let uri = command
        .split_once('\'')
        .and_then(|(_, rest)| rest.rsplit_once('\'').map(|(u, _)| u.to_string()))
        .expect("uri");
    let new_bundle = control_client::enroll(&grpc, &uri).await;
    assert_eq!(new_bundle.client_id, client_id, "identity is stable");
    assert_ne!(new_bundle.token, old_token, "fresh bearer minted");

    // Pin: the live session is dropped at redeem time…
    assert!(
        session.stream_ended(Duration::from_secs(5)).await,
        "redeem disconnects the live session today"
    );
    // …the old bearer no longer authenticates…
    let old = TestControlClient::try_connect(&grpc, &pin, &old_token).await;
    assert!(old.is_err(), "old token must be dead after redeem");
    // …and the new bearer works.
    let _fresh = TestControlClient::connect(&grpc, &pin, &new_bundle.token).await;
}

/// A consumed enrollment code cannot be redeemed twice; recovery from a
/// lost redemption response is a NEW invitation, which supersedes nothing
/// that still works (the client that never wrote its bundle keeps... the
/// broken state — that is exactly the lock-out ADR 0008 later removes;
/// here we only pin that the second redeem fails cleanly).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consumed_code_cannot_be_redeemed_twice() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    let uri = common::create_enrollment_uri(&addr, "enr-once").await;
    let parsed = control_client::parse_enrollment_uri(&uri);
    let _bundle = control_client::enroll(&grpc, &uri).await;

    // Second redeem of the same code fails.
    let _ = parsed;
    let second = control_client::try_enroll(&grpc, &uri).await;
    assert!(second.is_err(), "consumed code must be rejected");
}

/// Redeeming a rotation invitation whose client was permanently deleted
/// RE-MATERIALIZES the client under the same id today
/// (enrollment_store.rs re-insert). Slice 016 preserves this; the staged-
/// enrollment slice removes it (ADR 0008: no invitation can recreate a
/// permanently deleted Client). Pinned so that later change is explicit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_client_rematerializes_on_rotation_redeem_today() {
    let server = common::spawn_server("");
    let (grpc, addr) = server.wait_listening(Duration::from_secs(15));
    // Enroll (no live session needed) and grab the client id.
    let uri = common::create_enrollment_uri(&addr, "enr-del").await;
    let _bundle = control_client::enroll(&grpc, &uri).await;
    let client_id = common::client_id_for_name(&addr, "enr-del").await;

    // Issue a rotation invitation, then permanently delete the client.
    let (status, body) = common::post_json(
        &addr,
        &format!("/v1/clients/{client_id}/enrollment"),
        &serde_json::json!({ "ttl_secs": 300 }),
    )
    .await;
    assert!(
        status.is_success(),
        "rotation issue failed: {status} {body}"
    );
    let uri2 = body["command"]
        .as_str()
        .and_then(|c| c.split_once('\''))
        .and_then(|(_, rest)| rest.rsplit_once('\'').map(|(u, _)| u.to_string()))
        .expect("uri");
    let (status, body) = common::post_json(
        &addr,
        &format!("/v1/clients/{client_id}/revoke"),
        &serde_json::Value::Null,
    )
    .await;
    assert!(status.is_success(), "revoke failed: {status} {body}");
    let (status, body) = common::delete(&addr, &format!("/v1/clients/{client_id}")).await;
    assert!(status.is_success(), "delete client failed: {status} {body}");
    assert!(
        common::list_clients(&addr)
            .await
            .as_array()
            .expect("array")
            .iter()
            .all(|c| c["client_id"].as_str() != Some(client_id.as_str())),
        "client gone after delete"
    );

    // Redeem the orphaned rotation invitation: today it re-creates the
    // client under the SAME id.
    let bundle2 = control_client::enroll(&grpc, &uri2).await;
    assert_eq!(
        bundle2.client_id, client_id,
        "re-materialized under the same id (pinned pre-staged-enrollment behavior)"
    );
    assert!(
        common::list_clients(&addr)
            .await
            .as_array()
            .expect("array")
            .iter()
            .any(|c| c["client_id"].as_str() == Some(client_id.as_str())),
        "client re-appeared in the roster listing"
    );
}

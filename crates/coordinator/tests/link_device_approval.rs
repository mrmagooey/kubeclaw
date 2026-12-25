//! Who may decide a `link_device` approval (an owner in their own session only), and that every other approval is unchanged. The
//! pending row of a real gated turn is relabelled with the `link_device` reason, so the live (registry) path is the real one.

mod common;

use common::approvals_world::*;
use common::delegated_http as dh;
use common::grant_role;
use common::{done, insert_user};
use kubeclaw_coordinator::admin::approval_api::decisions_refused_count;
use kubeclaw_coordinator::turn::approval::Decision;
use kubeclaw_coordinator::turn::control::Owner;
use kubeclaw_store::access_grant::Scope;
use serde_json::{json, Value};
use uuid::Uuid;

const REFUSAL: &str = "this approval can only be decided by its owner in their own session";

async fn relabel(w: &W, id: Uuid) {
    let reasons = json!([{"kind": "link_device", "identity": kubeclaw_coordinator::identity_link::identity_hash12(CHAN, "alice-phone")}]);
    sqlx::query("UPDATE approval_request SET reasons = $2 WHERE id = $1")
        .bind(id)
        .bind(reasons)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn state_of(w: &W, id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn expect_refused(r: &(u16, Value), who: &str) {
    assert!(
        r.0 == 403 && r.1["code"] == "approval_owner_interactive_only" && r.1["message"] == REFUSAL,
        "{who}: {} {}",
        r.0,
        r.1
    );
}

async fn operator_deny(w: &W, op: &str, id: Uuid) -> (u16, Value) {
    let r = w
        .http
        .post(url(w, &format!("/admin/approvals/{id}/deny")))
        .bearer_auth(op)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn delegate(w: &W) -> String {
    let bob = insert_user(&w.pool, "bob").await;
    seed_password(&w.pool, bob).await;
    dh::grant(&w.pool, "bob", "alice", &[Scope::ApprovalsDecide], "alice").await;
    grant_role(
        &w.pool,
        "user",
        &bob.0.to_string(),
        "invoke",
        "capability:mail",
    )
    .await;
    common::http_login(w.addr, "bob", PASSWORD).await
}

async fn delegate_decide(w: &W, token: &str, id: Uuid, sha: &str) -> (u16, Value) {
    let r = w
        .http
        .post(url(w, &format!("/v1/delegated/approvals/{id}/decision")))
        .bearer_auth(token)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn only_the_owner_in_their_session_decides_a_live_link_device_approval() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    relabel(&w, id).await;
    let before = decisions_refused_count("owner_interactive_only");
    let (_, key) = mint_key(&w, "k", true).await;
    let op = admin_with(&w, "op", "admin").await;
    let bob = delegate(&w).await;

    expect_refused(
        &decide_as(&w, &key, id, "approve", &sha).await,
        "an approvals key",
    );
    expect_refused(
        &decide_as(&w, &key, id, "deny", &sha).await,
        "an approvals key denying",
    );
    expect_refused(&operator_deny(&w, &op, id).await, "an operator");
    expect_refused(&delegate_decide(&w, &bob, id, &sha).await, "a delegate");
    assert_eq!(state_of(&w, id).await, "pending", "no state change");
    // The counter is process-wide and the tests of this binary run side by side: at least these four.
    assert!(decisions_refused_count("owner_interactive_only") >= before + 4);

    let (status, body) = decide(&w, id, "approve", &sha).await;
    assert_eq!(status, 200, "{body}");
    finish(&w, r).await;
    assert_eq!(state_of(&w, id).await, "approved");
}

#[tokio::test]
async fn the_owner_decides_a_link_device_approval_on_their_channel_session() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    relabel(&w, id).await;
    let owner = Owner::new(w.alice, NATIVE);
    let decided = kubeclaw_coordinator::turn::approval_decide::decide_control(
        &w.deps,
        CHAN,
        "c1",
        &owner,
        &id.to_string(),
        &sha,
        Decision::Approve,
    )
    .await;
    assert!(decided, "the owner's own channel session decides it");
    finish(&w, r).await;
    assert_eq!(state_of(&w, id).await, "approved");
}

#[tokio::test]
async fn a_channel_decision_by_another_user_does_not_decide_a_link_device_approval() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    relabel(&w, id).await;
    let mallory = insert_user(&w.pool, "mallory").await;
    let other = Owner::new(mallory, "mallory-native");
    assert!(
        !kubeclaw_coordinator::turn::approval_decide::decide_control(
            &w.deps,
            CHAN,
            "c1",
            &other,
            &id.to_string(),
            &sha,
            Decision::Approve
        )
        .await
    );
    assert_eq!(state_of(&w, id).await, "pending");
    assert_eq!(decide(&w, id, "deny", &sha).await.0, 200);
    finish(&w, r).await;
}

#[tokio::test]
async fn a_parked_link_device_approval_is_refused_to_a_key_an_operator_and_a_delegate() {
    let w = world(vec![]).await;
    let (_run, id) = dh::park_run_rows(&w.pool, "alice", "M").await;
    // The stored form of a parked capability call, so the delegate's own tool grant covers it and only the owner-only rule stops them.
    sqlx::query("UPDATE approval_request SET source = $2, tool = 'mail__send', required_resources = $3 WHERE id = $1")
        .bind(id)
        .bind(json!({"kind": "capability", "capability": "mail"}))
        .bind(vec!["capability:mail/send".to_string()])
        .execute(&w.pool)
        .await
        .unwrap();
    relabel(&w, id).await;
    let sha: String =
        sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let (_, key) = mint_key(&w, "k", true).await;
    let op = admin_with(&w, "op", "admin").await;
    let bob = delegate(&w).await;
    expect_refused(
        &decide_as(&w, &key, id, "approve", &sha).await,
        "an approvals key",
    );
    expect_refused(&operator_deny(&w, &op, id).await, "an operator");
    expect_refused(&delegate_decide(&w, &bob, id, &sha).await, "a delegate");
    assert_eq!(state_of(&w, id).await, "pending");
    // The owner's session still decides it.
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    assert_eq!(state_of(&w, id).await, "approved");
}

#[tokio::test]
async fn an_ordinary_approval_is_still_decidable_by_a_key_an_operator_and_a_delegate() {
    let w = world(vec![
        batch("c1"),
        done(),
        batch("c2"),
        done(),
        batch("c3"),
        done(),
    ])
    .await;
    let (_, key) = mint_key(&w, "k", true).await;
    let op = admin_with(&w, "op", "admin").await;
    let bob = delegate(&w).await;
    let (r1, id1, sha1) = start(&w, "c1").await;
    assert_eq!(
        decide_as(&w, &key, id1, "approve", &sha1).await.0,
        200,
        "an approvals key"
    );
    finish(&w, r1).await;
    let (r2, id2, _) = start(&w, "c2").await;
    assert_eq!(operator_deny(&w, &op, id2).await.0, 200, "an operator");
    finish(&w, r2).await;
    let (r3, id3, sha3) = start(&w, "c3").await;
    assert_eq!(
        delegate_decide(&w, &bob, id3, &sha3).await.0,
        200,
        "a delegate"
    );
    finish(&w, r3).await;
}

#[tokio::test]
async fn another_users_session_cannot_decide_a_link_device_approval() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    relabel(&w, id).await;
    let mallory = insert_user(&w.pool, "mallory").await;
    seed_password(&w.pool, mallory).await;
    let theirs = common::http_login(w.addr, "mallory", PASSWORD).await;
    let (status, body) = decide_as(&w, &theirs, id, "approve", &sha).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(state_of(&w, id).await, "pending");
    assert_eq!(decide(&w, id, "deny", &sha).await.0, 200);
    finish(&w, r).await;
}

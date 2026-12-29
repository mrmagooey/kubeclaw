//! A notice grant turned off through `DELETE /v1/notice-grants` stops the delivery side: the worker drops the queued direct row
//! and `POST /v1/notices` answers the empty `404`. The admin router, the gateway router and the worker pass share one Postgres.
mod common;

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing, ScopeClaim};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::hook_notice::run_hook_notice_pass;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::channel::{coordinator_msg, CoordinatorMsg, Features};
use kubeclaw_store::hook_notice::{direct_dedupe_key, enqueue_direct, DirectOutcome, NewNotice};
use kubeclaw_store::notice_grant;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

const CHAN: &str = "chan-d";
const CAP: &str = "echo";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    policy: SqlPolicyEngine,
    admin: std::net::SocketAddr,
    gateway: std::net::SocketAddr,
    alice: Uuid,
    bob: Uuid,
    alice_token: String,
    svc_token: String,
}

fn service_claims(sub: Uuid) -> DelegationClaims {
    DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: format!("capability:{CAP}"),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: ScopeClaim::Unscoped,
    }
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    common::seed_capability_with_uses(&pool, CAP, "http://echo.invalid", json!({"notices": true}))
        .await;
    let alice = common::insert_user(&pool, "alice").await;
    let bob = common::insert_user(&pool, "bob").await;
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:echo', 'service', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "room")
        .await
        .unwrap();
    for u in [alice, bob] {
        common::grant_both(&pool, &u, CHAN, &format!("capability:{CAP}")).await;
        notice_grant::grant(&pool, u.0, CAP, CHAN, "room")
            .await
            .unwrap();
    }
    common::approvals_world::seed_password(&pool, alice).await;
    let admin = common::spawn_admin_server(pool.clone()).await;
    let alice_token = common::http_login(admin, "alice", common::approvals_world::PASSWORD).await;

    let ring = KeyRing::generate("k1");
    let policy = SqlPolicyEngine::new(pool.clone());
    let state = Arc::new(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let svc_token = ring
        .mint_delegation(&service_claims(svc), Duration::from_secs(3600))
        .unwrap();

    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    W {
        pool,
        _g: g,
        registry,
        sink,
        policy,
        admin,
        gateway,
        alice: alice.0,
        bob: bob.0,
        alice_token,
        svc_token,
    }
}

fn attach(w: &W) -> mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>> {
    let (tx, rx) = mpsc::channel(64);
    w.registry.attach(
        CHAN.to_string(),
        Features {
            tool_events: true,
            ..Default::default()
        },
        tx,
        "h".to_string(),
    );
    rx
}

/// The text of every End frame, in order.
fn texts(rx: &mut mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.unwrap().payload {
            out.push(e.text);
        }
    }
    out
}

async fn queue_direct(w: &W, user: Uuid, key: &str, text: &str) {
    let n = NewNotice {
        principal: user,
        capability: CAP.into(),
        hook: "direct".into(),
        channel_instance: CHAN.into(),
        conversation_ref: "room".into(),
        turn_ref: None,
        text: text.into(),
        dedupe_key: direct_dedupe_key(CAP, user, key),
    };
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        enqueue_direct(&mut tx, &n).await.unwrap(),
        DirectOutcome::Queued
    );
    tx.commit().await.unwrap();
}

async fn rows_of(w: &W, user: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_notice WHERE principal = $1")
        .bind(user)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn api_delete(w: &W, path: &str) -> u16 {
    reqwest::Client::new()
        .delete(format!("http://{}{path}", w.admin))
        .bearer_auth(&w.alice_token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn post_notice(w: &W, user: Uuid, text: &str) -> (u16, String) {
    let r = reqwest::Client::new()
        .post(format!("http://{}/v1/notices", w.gateway))
        .header("content-type", "application/json")
        .header("x-kubeclaw-delegation", &w.svc_token)
        .body(json!({"principal": user.to_string(), "text": text}).to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test]
async fn an_api_revoke_stops_a_queued_notice() {
    let w = world().await;
    let mut rx = attach(&w);
    queue_direct(&w, w.alice, "k", "subject").await;
    queue_direct(&w, w.bob, "k", "control").await;
    assert_eq!(api_delete(&w, "/v1/notice-grants/echo").await, 204);
    let sent = run_hook_notice_pass(&w.pool, w.sink.as_ref(), &w.policy)
        .await
        .unwrap();
    assert_eq!(sent, 1, "only the control row is sent");
    assert_eq!(texts(&mut rx), ["echo: control"]);
    assert_eq!(
        rows_of(&w, w.alice).await,
        0,
        "the revoked user's row is deleted"
    );
    assert_eq!(rows_of(&w, w.bob).await, 1);
    // A later grant (what `/notices on` does) does not revive the deleted row.
    notice_grant::grant(&w.pool, w.alice, CAP, CHAN, "room")
        .await
        .unwrap();
    let sent = run_hook_notice_pass(&w.pool, w.sink.as_ref(), &w.policy)
        .await
        .unwrap();
    assert_eq!(sent, 0);
    assert!(texts(&mut rx).is_empty());
    assert_eq!(rows_of(&w, w.alice).await, 0);
}

#[tokio::test]
async fn an_api_revoke_makes_the_route_answer_the_empty_404() {
    let w = world().await;
    let (status, _) = post_notice(&w, w.alice, "before").await;
    assert_eq!(
        status, 202,
        "the route accepts a notice while the grant stands"
    );
    assert_eq!(api_delete(&w, "/v1/notice-grants").await, 204);
    let (status, body) = post_notice(&w, w.alice, "after").await;
    assert_eq!((status, body.as_str()), (404, ""));
    let (status, _) = post_notice(&w, w.bob, "bob").await;
    assert_eq!(status, 202, "another user's grant is untouched");
}

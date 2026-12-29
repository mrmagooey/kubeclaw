//! The SDK's `Tasks` client against the real gateway router over a real Postgres. The capability is `echo` (declares tasks),
//! its service principal `svc:echo` holds the service token.
mod common;
use common::create_task_row;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_capability_sdk::{GatewayError, ListTasks, TaskState, Tasks};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    user: Uuid,
    svc_token: String,
    _g: kubeclaw_test_support::Guard,
}

fn svc_claims(svc: Uuid, capability: &str) -> DelegationClaims {
    DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: format!("capability:{capability}"),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

async fn insert_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ($1, $2, 'active') RETURNING id"#,
    )
    .bind(name)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn insert_capability(pool: &PgPool, name: &str, uses: Value) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(&uses)
        .execute(pool)
        .await
        .unwrap();
}

/// A gateway over `pool`: its address and state.
async fn serve(pool: &PgPool, ring: &KeyRing) -> (std::net::SocketAddr, Arc<GatewayState>) {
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
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state)
}

async fn world() -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let (addr, _state) = serve(&pool, &ring).await;
    common::insert_channel(&pool, "chan").await;
    let user = insert_user(&pool, "u", "human").await;
    let svc = insert_user(&pool, "svc:echo", "service").await;
    insert_capability(&pool, "echo", json!({"tasks": true, "llm": true})).await;
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    common::grant_both(&pool, &PrincipalId(user), "chan", "capability:echo").await;
    let svc_token = ring
        .mint_delegation(&svc_claims(svc, "echo"), Duration::from_secs(3600))
        .unwrap();
    Gw {
        addr,
        pool,
        ring,
        user,
        svc_token,
        _g: g,
    }
}

/// A second capability that declares tasks, with its own service principal; returns its token.
async fn second_capability(gw: &Gw, name: &str) -> String {
    insert_capability(&gw.pool, name, json!({"tasks": true})).await;
    let svc = insert_user(&gw.pool, &format!("svc:{name}"), "service").await;
    gw.ring
        .mint_delegation(&svc_claims(svc, name), Duration::from_secs(3600))
        .unwrap()
}

async fn new_task(gw: &Gw, capability: &str, ext: &str) -> TaskId {
    create_task_row(
        &gw.pool,
        PrincipalId(gw.user),
        "chan",
        "conv",
        capability,
        ext,
        None,
    )
    .await
    .id
}

fn client(gw: &Gw, token: &str) -> Tasks {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    Tasks::new(http, format!("http://{}", gw.addr), token)
}

async fn read_http(gw: &Gw, ext: &str) -> Value {
    let resp = reqwest::Client::new()
        .get(format!("http://{}/v1/tasks/{ext}", gw.addr))
        .header("x-kubeclaw-delegation", &gw.svc_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    resp.json().await.unwrap()
}

fn as_json(t: &TaskState) -> Value {
    json!({"external_id": t.external_id, "status": t.status, "deadline_at": t.deadline_at,
        "ended_at": t.ended_at, "end_reason": t.end_reason, "actor": t.actor})
}

#[tokio::test]
async fn tasks_get_extend_and_list_through_two_pages() {
    let gw = world().await;
    let tasks = client(&gw, &gw.svc_token);
    for ext in ["t-1", "t-2", "t-3"] {
        new_task(&gw, "echo", ext).await;
        // Distinct creation times, so the order is the creation order reversed.
        sqlx::query("UPDATE task SET created_at = now() - make_interval(secs => $2) WHERE external_key = $1")
            .bind(ext)
            .bind(match ext { "t-1" => 30.0_f64, "t-2" => 20.0, _ => 10.0 })
            .execute(&gw.pool)
            .await
            .unwrap();
    }
    let mut q = ListTasks::default();
    q.limit = Some(2);
    let first = tasks.list(&q).await.unwrap();
    let ids = |p: &[TaskState]| p.iter().map(|t| t.external_id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&first.items), ["t-3", "t-2"]);
    q.cursor = Some(first.next_cursor.clone().expect("a second page"));
    let second = tasks.list(&q).await.unwrap();
    assert_eq!(ids(&second.items), ["t-1"]);
    assert!(second.next_cursor.is_none());
    for t in first.items.iter().chain(&second.items) {
        assert_eq!(&tasks.get(&t.external_id).await.unwrap(), t);
        assert_eq!(as_json(t), read_http(&gw, &t.external_id).await);
        assert!(t.is_running() && !t.is_over());
    }
    // extend: the answer is the stored deadline.
    let new = tasks.extend("t-3", 7200).await.unwrap();
    assert_eq!(tasks.get("t-3").await.unwrap().deadline_at, new);
}

#[tokio::test]
async fn a_foreign_id_is_not_found() {
    let gw = world().await;
    let other = second_capability(&gw, "other").await;
    new_task(&gw, "other", "theirs").await;
    new_task(&gw, "echo", "mine").await;
    let tasks = client(&gw, &gw.svc_token);
    assert!(matches!(
        tasks.get("theirs").await,
        Err(GatewayError::NotFound)
    ));
    assert!(matches!(
        tasks.get("nope").await,
        Err(GatewayError::NotFound)
    ));
    assert!(matches!(
        tasks.extend("theirs", 7200).await,
        Err(GatewayError::NotFound)
    ));
    assert!(tasks.get("mine").await.is_ok());
    assert!(client(&gw, &other).get("theirs").await.is_ok());
}

#[tokio::test]
async fn an_earlier_deadline_is_invalid_deadline_with_the_servers_message() {
    let gw = world().await;
    new_task(&gw, "echo", "t").await;
    let tasks = client(&gw, &gw.svc_token);
    tasks.extend("t", 7200).await.unwrap();
    match tasks.extend("t", 60).await {
        Err(GatewayError::InvalidDeadline(m)) => assert_eq!(
            m,
            "invalid_deadline: the new deadline cannot be earlier than the current one"
        ),
        other => panic!("{other:?}"),
    }
    match tasks.extend("t", 0).await {
        Err(GatewayError::InvalidDeadline(m)) => assert_eq!(
            m,
            "invalid_deadline: deadline_seconds must be an integer from 1 to 604800"
        ),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_cancelled_task_gives_task_ended_on_extend() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t").await;
    task::admin_cancel_task(&gw.pool, id, PrincipalId(gw.user))
        .await
        .unwrap();
    let tasks = client(&gw, &gw.svc_token);
    assert!(matches!(
        tasks.extend("t", 7200).await,
        Err(GatewayError::TaskEnded)
    ));
    let t = tasks.get("t").await.unwrap();
    assert_eq!((t.status.as_str(), t.is_over()), ("cancelled", true));
}

#[tokio::test]
async fn the_sdk_cancels_through_the_real_router() {
    let gw = world().await;
    new_task(&gw, "echo", "t").await;
    let tasks = client(&gw, &gw.svc_token);
    let t = tasks.cancel("t", Some("no longer needed")).await.unwrap();
    assert_eq!(
        (t.status.as_str(), t.actor.as_deref(), t.is_over()),
        ("cancelled", Some("capability"), true)
    );
    assert_eq!(tasks.get("t").await.unwrap(), t);
    assert!(matches!(
        tasks.cancel("t", None).await,
        Err(GatewayError::TaskEnded)
    ));
    assert!(matches!(
        tasks.cancel("nope", None).await,
        Err(GatewayError::NotFound)
    ));
}

#[tokio::test]
async fn list_filters_by_status() {
    let gw = world().await;
    new_task(&gw, "echo", "live").await;
    let stopped = new_task(&gw, "echo", "stopped").await;
    task::admin_cancel_task(&gw.pool, stopped, PrincipalId(gw.user))
        .await
        .unwrap();
    let tasks = client(&gw, &gw.svc_token);
    for (status, want) in [("running", "live"), ("cancelled", "stopped")] {
        let mut q = ListTasks::default();
        q.status = Some(status.into());
        let page = tasks.list(&q).await.unwrap();
        let got: Vec<&str> = page.items.iter().map(|t| t.external_id.as_str()).collect();
        assert_eq!(got, [want], "{status}");
    }
    let mut q = ListTasks::default();
    q.status = Some("bogus".into());
    assert!(matches!(
        tasks.list(&q).await,
        Err(GatewayError::Refused { status: 400, .. })
    ));
}

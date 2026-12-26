//! `GET /v1/tasks/:external_id`: a capability reads the state of its own task. The real gateway router over a real
//! Postgres, driven over HTTP. The capability is `echo` (declares tasks), its service principal `svc:echo` holds the
//! service token.
mod common;
use common::{create_task_row, gateway_code};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, ResultFiltered, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(20);

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    user: Uuid,
    svc: Uuid,
    svc_token: String,
    _g: kubeclaw_test_support::Guard,
}

fn svc_claims(svc: Uuid, capability: &str, epoch: i32) -> DelegationClaims {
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
        epoch: Some(epoch),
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

async fn world() -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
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
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::insert_channel(&pool, "chan").await;
    let user = insert_user(&pool, "u", "human").await;
    let svc = insert_user(&pool, "svc:echo", "service").await;
    insert_capability(&pool, "echo", json!({"tasks": true, "llm": true})).await;
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    let svc_token = ring
        .mint_delegation(&svc_claims(svc, "echo", 0), Duration::from_secs(3600))
        .unwrap();
    Gw {
        addr,
        pool,
        ring,
        user,
        svc,
        svc_token,
        _g: g,
    }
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

async fn send(
    gw: &Gw,
    method: &str,
    path: &str,
    token: Option<&str>,
) -> (u16, String, reqwest::header::HeaderMap) {
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut req = reqwest::Client::new().request(m, format!("http://{}{path}", gw.addr));
    if let Some(t) = token {
        req = req.header("x-kubeclaw-delegation", t);
    }
    let resp = tokio::time::timeout(HANG, req.send())
        .await
        .expect("no hang")
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, resp.text().await.unwrap(), headers)
}

async fn read(gw: &Gw, ext: &str) -> (u16, Value) {
    let (s, b, h) = send(gw, "GET", &format!("/v1/tasks/{ext}"), Some(&gw.svc_token)).await;
    if s == 200 {
        assert_eq!(h.get("cache-control").unwrap(), "no-store");
    }
    (s, serde_json::from_str(&b).unwrap_or(Value::Null))
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

const READ_KEYS: [&str; 6] = [
    "actor",
    "deadline_at",
    "end_reason",
    "ended_at",
    "external_id",
    "status",
];

#[tokio::test]
async fn a_running_task_reads_running_with_its_deadline() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let (s, v) = read(&gw, "t-1").await;
    assert_eq!(s, 200);
    assert_eq!(keys(&v), READ_KEYS);
    assert_eq!(v["external_id"], "t-1");
    assert_eq!(v["status"], "running");
    assert!(v["ended_at"].is_null() && v["end_reason"].is_null() && v["actor"].is_null());
    let row = task::get_task(&gw.pool, id).await.unwrap().unwrap();
    assert_eq!(v["deadline_at"], row.deadline_at.to_rfc3339());
    // The id is case-insensitive like every other task route.
    assert_eq!(read(&gw, "T-1").await.0, 200);
}

#[tokio::test]
async fn completed_failed_cancelled_and_timed_out_rows_read_their_end_vocabulary() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    let ok = json!([{"type": "text", "text": "done"}]);
    // completed and failed
    new_task(&gw, "echo", "c-1").await;
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        "c-1",
        &ok,
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    new_task(&gw, "echo", "f-1").await;
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        "f-1",
        &ok,
        true,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    for (ext, status) in [("c-1", "completed"), ("f-1", "failed")] {
        let (s, v) = read(&gw, ext).await;
        assert_eq!(s, 200, "{ext}");
        assert_eq!(v["status"], status);
        assert_eq!(v["end_reason"], status);
        assert!(v["actor"].is_null(), "{ext}");
        assert!(v["ended_at"].is_string(), "{ext}");
    }
    // cancelled by the tool (the user), by an admin, and by the sweep of a removed capability
    let by_tool = new_task(&gw, "echo", "x-tool").await;
    task::cancel_owned_task(&gw.pool, principal, "chan", "conv", by_tool)
        .await
        .unwrap();
    let by_admin = new_task(&gw, "echo", "x-admin").await;
    task::admin_cancel_task(&gw.pool, by_admin, principal)
        .await
        .unwrap();
    for (ext, actor) in [("x-tool", "user"), ("x-admin", "operator")] {
        let (s, v) = read(&gw, ext).await;
        assert_eq!(s, 200, "{ext}");
        assert_eq!(v["status"], "cancelled");
        assert_eq!(v["end_reason"], "cancelled");
        assert_eq!(v["actor"], actor, "{ext}");
        assert!(v["ended_at"].is_string());
    }
    new_task(&gw, "echo", "x-removed").await;
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    task::cancel_removed_capabilities(&gw.pool, 10)
        .await
        .unwrap();
    // The manifest no longer declares tasks, so the read itself is refused; read it as the declared capability again.
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = read(&gw, "x-removed").await;
    assert_eq!(s, 200);
    assert_eq!(v["end_reason"], "tasks_undeclared");
    assert_eq!(v["actor"], "operator");
    // timed out by the sweep
    new_task(&gw, "echo", "t-out").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 minute' WHERE external_key = 't-out'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    task::timeout_overdue(&gw.pool, 10).await.unwrap();
    let (s, v) = read(&gw, "t-out").await;
    assert_eq!(s, 200);
    assert_eq!(v["status"], "timed_out");
    assert_eq!(v["end_reason"], "deadline");
    assert_eq!(v["actor"], "system");
    assert!(v["ended_at"].is_string());
}

#[tokio::test]
async fn an_overdue_running_task_reads_timed_out_without_ended_at_and_the_sweep_writes_the_same_status(
) {
    let gw = world().await;
    let id = new_task(&gw, "echo", "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 minute' WHERE id = $1")
        .bind(id.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, before) = read(&gw, "late").await;
    assert_eq!(s, 200);
    assert_eq!(before["status"], "timed_out");
    assert!(before["ended_at"].is_null());
    assert_eq!(before["end_reason"], "deadline");
    assert_eq!(before["actor"], "system");
    let stored = task::get_task(&gw.pool, id).await.unwrap().unwrap();
    assert_eq!(stored.status.as_str(), "running", "the read wrote nothing");
    task::timeout_overdue(&gw.pool, 10).await.unwrap();
    let (_, after) = read(&gw, "late").await;
    assert_eq!(after["status"], before["status"]);
    assert_eq!(after["end_reason"], before["end_reason"]);
    assert!(after["ended_at"].is_string(), "the sweep sets ended_at");
}

#[tokio::test]
async fn the_read_never_carries_the_cancel_cause_or_the_result() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    let id = new_task(&gw, "echo", "x-1").await;
    task::cancel_owned_task(&gw.pool, principal, "chan", "conv", id)
        .await
        .unwrap();
    let (s, b, _) = send(&gw, "GET", "/v1/tasks/x-1", Some(&gw.svc_token)).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&v), READ_KEYS);
    let row = task::get_task(&gw.pool, id).await.unwrap().unwrap();
    assert!(
        row.cancel_reason.is_some() && row.cancelled_by.is_some(),
        "the row has a cause"
    );
    assert!(
        !b.contains("cancelled_by")
            && !b.contains("cancel_reason")
            && !b.contains(&principal.0.to_string())
    );
    // A completed row with a result and a progress note.
    new_task(&gw, "echo", "c-1").await;
    sqlx::query("UPDATE task SET progress_note = 'halfway there', progress_at = now() WHERE external_key = 'c-1'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let content = json!([{"type": "text", "text": "secret result text"}]);
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        "c-1",
        &content,
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    let (s, b, _) = send(&gw, "GET", "/v1/tasks/c-1", Some(&gw.svc_token)).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&v), READ_KEYS);
    assert!(!b.contains("secret result") && !b.contains("halfway") && !b.contains("task c-1"));
}

#[tokio::test]
async fn read_refusals_match_progress() {
    let gw = world().await;
    new_task(&gw, "echo", "t-1").await;
    let path = "/v1/tasks/t-1";
    assert_eq!(send(&gw, "GET", path, None).await.0, 401, "no token");
    assert_eq!(send(&gw, "GET", path, Some("garbage")).await.0, 401);
    let turn = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: Some(DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Turn,
                turn_id: Some("t".into()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&turn)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let mut deep = svc_claims(gw.svc, "echo", 0);
    deep.depth = 2;
    let deep = gw
        .ring
        .mint_delegation(&deep, Duration::from_secs(60))
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&deep)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let (s, b, _) = send(&gw, "GET", "/v1/tasks/bad%20id", Some(&gw.svc_token)).await;
    assert_eq!(s, 400, "{b}");
    let (s, _, _) = send(&gw, "POST", path, Some(&gw.svc_token)).await;
    assert_eq!(s, 405);
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    // Control: the same call succeeds once everything is restored.
    assert_eq!(read(&gw, "t-1").await.0, 200);
}

#[tokio::test]
async fn erased_foreign_and_unknown_ids_answer_alike_on_the_read() {
    let gw = world().await;
    insert_capability(&gw.pool, "other", json!({"tasks": true})).await;
    let other_svc = insert_user(&gw.pool, "svc:other", "service").await;
    let other_token = gw
        .ring
        .mint_delegation(
            &svc_claims(other_svc, "other", 0),
            Duration::from_secs(3600),
        )
        .unwrap();
    new_task(&gw, "other", "theirs").await;
    let erased = new_task(&gw, "echo", "erased-one").await;
    task::admin_cancel_task(&gw.pool, erased, PrincipalId(gw.user))
        .await
        .unwrap();
    sqlx::query("UPDATE task SET cancelled_by = 'system:principal_erased' WHERE id = $1")
        .bind(erased.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    new_task(&gw, "echo", "mine").await;
    let names = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<String> = h
            .keys()
            .map(|k| k.as_str().to_string())
            .filter(|k| k != "date")
            .collect();
        n.sort();
        n
    };
    let mut seen = Vec::new();
    for (token, ext) in [
        (&gw.svc_token, "erased-one"),
        (&gw.svc_token, "theirs"),
        (&gw.svc_token, "never-existed"),
    ] {
        let (s, b, h) = send(&gw, "GET", &format!("/v1/tasks/{ext}"), Some(token)).await;
        assert_eq!((s, b.as_str()), (404, ""), "{ext}");
        seen.push(names(&h));
        // The erased row is probed first: it alone must already have taken the capability's one probe slot.
        let probes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny'",
        )
        .fetch_one(&gw.pool)
        .await
        .unwrap();
        assert_eq!(probes, 1, "exactly one probe row after {ext}");
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
    let _ = &other_token;
    // Control: its own live id is 200.
    assert_eq!(read(&gw, "mine").await.0, 200);
}

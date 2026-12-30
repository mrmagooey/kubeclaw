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
    common::grant_both(&pool, &PrincipalId(user), "chan", "capability:echo").await;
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
async fn a_self_cancelled_task_reads_actor_capability() {
    let gw = world().await;
    new_task(&gw, "echo", "sc-1").await;
    assert!(matches!(
        task::cancel_by_capability(
            &gw.pool,
            "echo",
            "sc-1",
            Some("secret reason text"),
            task::ResultFiltered::None
        )
        .await
        .unwrap(),
        task::CapabilityCancelOutcome::Cancelled(_)
    ));
    let (s, b, _) = send(&gw, "GET", "/v1/tasks/sc-1", Some(&gw.svc_token)).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&v), READ_KEYS);
    assert_eq!(v["status"], "cancelled");
    assert_eq!(v["end_reason"], "cancelled");
    assert_eq!(v["actor"], "capability");
    assert!(v["ended_at"].is_string());
    assert!(
        !b.contains("secret reason"),
        "the read never carries the reason: {b}"
    );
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
    let pairs = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<(String, Vec<u8>)> = h
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
            .filter(|(k, _)| k != "date")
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
        seen.push(pairs(&h));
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
    // Control: its own live id is 200.
    assert_eq!(read(&gw, "mine").await.0, 200);
}

// ---- POST /v1/tasks/:external_id/extend ----------------------------------------------------------------------------

async fn post_body(
    gw: &Gw,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, String, reqwest::header::HeaderMap) {
    let mut req = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .header("content-type", "application/json")
        .body(body.to_string());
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

async fn extend_raw(gw: &Gw, ext: &str, body: &str) -> (u16, String) {
    let (s, b, h) = post_body(
        gw,
        &format!("/v1/tasks/{ext}/extend"),
        Some(&gw.svc_token),
        body,
    )
    .await;
    if s == 200 {
        assert_eq!(h.get("cache-control").unwrap(), "no-store");
    }
    (s, b)
}

async fn extend(gw: &Gw, ext: &str, seconds: i64) -> (u16, String) {
    extend_raw(gw, ext, &json!({"deadline_seconds": seconds}).to_string()).await
}

async fn row_of(gw: &Gw, id: TaskId) -> task::TaskRow {
    task::get_task(&gw.pool, id).await.unwrap().unwrap()
}

async fn extension_audits(gw: &Gw) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE verdict = 'allow' AND reason LIKE 'task deadline extended by capability %'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn extend_moves_the_deadline_to_created_at_plus_n_and_answers_it() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let before = row_of(&gw, id).await;
    let (s, b) = extend(&gw, "t-1", 7200).await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&v), ["deadline_at"]);
    let after = row_of(&gw, id).await;
    assert_eq!(
        after.deadline_at,
        before.created_at + chrono::Duration::seconds(7200)
    );
    assert_eq!(v["deadline_at"], after.deadline_at.to_rfc3339());
    // The read now reports the new deadline.
    let (_, r) = read(&gw, "t-1").await;
    assert_eq!(r["deadline_at"], after.deadline_at.to_rfc3339());
    // The id is case-insensitive.
    assert_eq!(extend(&gw, "T-1", 7300).await.0, 200);
}

#[tokio::test]
async fn extend_equal_is_a_200_no_op_with_no_audit_row() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let before = row_of(&gw, id).await;
    let n = (before.deadline_at - before.created_at).num_seconds();
    let (s, b) = extend(&gw, "t-1", n).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(row_of(&gw, id).await.deadline_at, before.deadline_at);
    assert_eq!(extension_audits(&gw).await, 0);
}

#[tokio::test]
async fn extend_earlier_is_400_invalid_deadline() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let before = row_of(&gw, id).await;
    let (s, b) = extend(&gw, "t-1", 3599).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (400, "invalid_deadline"),
        "{b}"
    );
    assert!(b.contains("earlier"), "{b}");
    assert_eq!(row_of(&gw, id).await.deadline_at, before.deadline_at);
}

#[tokio::test]
async fn extend_over_seven_days_is_400_and_the_row_is_unchanged() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let before = row_of(&gw, id).await;
    for bad in [
        "604801", "0", "-1", "3600.0", "\"3600\"", "null", "true", "1e4",
    ] {
        let (s, b) = extend_raw(&gw, "t-1", &format!("{{\"deadline_seconds\": {bad}}}")).await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (400, "invalid_deadline"),
            "{bad}: {b}"
        );
    }
    assert_eq!(row_of(&gw, id).await.deadline_at, before.deadline_at);
    // The maximum itself is accepted.
    assert_eq!(extend(&gw, "t-1", 604_800).await.0, 200);
}

#[tokio::test]
async fn extend_shape_errors_are_400_before_any_row_is_read() {
    let gw = world().await;
    new_task(&gw, "echo", "t-1").await;
    for body in [
        "nope",
        "[1]",
        "{}",
        r#"{"deadline_seconds": 1, "deadline_seconds": 2}"#,
        r#"{"other": 3600}"#,
    ] {
        // The same bad body is a 400 for an own id and for an unknown one: no row is consulted.
        for ext in ["t-1", "never-existed"] {
            let (s, b) = extend_raw(&gw, ext, body).await;
            assert_eq!(
                (s, gateway_code(&b).as_str()),
                (400, "invalid_request_error"),
                "{ext} {body}: {b}"
            );
        }
    }
    // An oversized body is refused too.
    let big = format!(
        r#"{{"deadline_seconds": 3600, "pad": "{}"}}"#,
        "x".repeat(2048)
    );
    assert_eq!(extend_raw(&gw, "t-1", &big).await.0, 413);
    // Control.
    assert_eq!(extend(&gw, "t-1", 3600).await.0, 200);
}

#[tokio::test]
async fn extend_on_a_finished_or_overdue_task_is_409_before_any_value_400() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    new_task(&gw, "echo", "done").await;
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        "done",
        &json!([{"type": "text", "text": "x"}]),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    let cancelled = new_task(&gw, "echo", "gone").await;
    task::admin_cancel_task(&gw.pool, cancelled, principal)
        .await
        .unwrap();
    let overdue = new_task(&gw, "echo", "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(overdue.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    for ext in ["done", "gone", "late"] {
        // A value that would be a 400 by itself still answers 409 first.
        for n in [10, 604_801, 7200] {
            let (s, b) = extend(&gw, ext, n).await;
            assert_eq!(
                (s, gateway_code(&b).as_str()),
                (409, "task_not_running"),
                "{ext} {n}: {b}"
            );
        }
    }
    // The overdue row's deadline did not move.
    let row = row_of(&gw, overdue).await;
    assert!(row.deadline_at < chrono::Utc::now());
}

#[tokio::test]
async fn extend_on_a_foreign_unknown_or_erased_id_is_the_empty_404_even_with_a_bad_value() {
    let gw = world().await;
    insert_capability(&gw.pool, "other", json!({"tasks": true})).await;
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
    let pairs = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<(String, Vec<u8>)> = h
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
            .filter(|(k, _)| k != "date")
            .collect();
        n.sort();
        n
    };
    let mut seen = Vec::new();
    for ext in ["erased-one", "theirs", "never-existed"] {
        // Read and extend (with a value that would be 400 on its own row) leave identically.
        let (s, b, h) = send(&gw, "GET", &format!("/v1/tasks/{ext}"), Some(&gw.svc_token)).await;
        assert_eq!((s, b.as_str()), (404, ""), "read {ext}");
        seen.push(pairs(&h));
        let (s, b, h) = post_body(
            &gw,
            &format!("/v1/tasks/{ext}/extend"),
            Some(&gw.svc_token),
            r#"{"deadline_seconds": 1}"#,
        )
        .await;
        assert_eq!((s, b.as_str()), (404, ""), "extend {ext}");
        seen.push(pairs(&h));
        let probes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny'",
        )
        .fetch_one(&gw.pool)
        .await
        .unwrap();
        assert_eq!(probes, 1, "one shared probe row after {ext}");
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
    // Control: its own live id is 200, and nothing foreign moved.
    assert_eq!(extend(&gw, "mine", 7200).await.0, 200);
}

#[tokio::test]
async fn extend_writes_one_audit_row_when_it_moved_the_deadline() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    assert_eq!(extend(&gw, "t-1", 7200).await.0, 200);
    assert_eq!(extension_audits(&gw).await, 1);
    let resource: String = sqlx::query_scalar(
        "SELECT resource FROM authz_audit WHERE reason LIKE 'task deadline extended by capability %'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(resource, format!("task:{}", id.0));
    // The same value again moves nothing and writes nothing; a refusal writes nothing.
    assert_eq!(extend(&gw, "t-1", 7200).await.0, 200);
    assert_eq!(extend(&gw, "t-1", 10).await.0, 400);
    assert_eq!(extension_audits(&gw).await, 1);
}

#[tokio::test]
async fn extend_refusals_match_progress() {
    let gw = world().await;
    new_task(&gw, "echo", "t-1").await;
    let path = "/v1/tasks/t-1/extend";
    let body = r#"{"deadline_seconds": 7200}"#;
    assert_eq!(post_body(&gw, path, None, body).await.0, 401, "no token");
    assert_eq!(post_body(&gw, path, Some("garbage"), body).await.0, 401);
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
    let (s, b, _) = post_body(&gw, path, Some(&turn), body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let (s, b, _) = post_body(&gw, "/v1/tasks/bad%20id/extend", Some(&gw.svc_token), body).await;
    assert_eq!(s, 400, "{b}");
    let (s, _, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!(s, 405);
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post_body(&gw, path, Some(&gw.svc_token), body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    // Control: restored, the same call succeeds.
    assert_eq!(extend(&gw, "t-1", 7200).await.0, 200);
}

#[tokio::test]
async fn an_extended_task_survives_the_timeout_sweep_past_its_old_deadline() {
    let gw = world().await;
    let plain = new_task(&gw, "echo", "plain").await;
    let extended = new_task(&gw, "echo", "long").await;
    assert_eq!(extend(&gw, "long", 7200).await.0, 200);
    // Move both rows back in time by the same amount (creation and deadline together): the old deadline is now past.
    let shift = |secs: i64| {
        let pool = gw.pool.clone();
        async move {
            sqlx::query(
                "UPDATE task SET created_at = created_at - $1::bigint * interval '1 second', \
                 deadline_at = deadline_at - $1::bigint * interval '1 second' WHERE id = ANY($2)",
            )
            .bind(secs)
            .bind(vec![plain.0, extended.0])
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    shift(4000).await;
    let due = task::timeout_overdue(&gw.pool, 100).await.unwrap();
    assert!(due.contains(&plain), "the unextended task is overdue");
    assert!(!due.contains(&extended), "the extended task is not");
    assert_eq!(
        row_of(&gw, extended).await.status,
        task::TaskStatus::Running
    );
    shift(4000).await;
    let due = task::timeout_overdue(&gw.pool, 100).await.unwrap();
    assert!(
        due.contains(&extended),
        "overdue only past the new deadline"
    );
}

#[tokio::test]
async fn running_children_keep_their_clamp_and_new_children_use_the_new_deadline() {
    let gw = world().await;
    let parent = new_task(&gw, "echo", "parent").await;
    let start = |n: u32| {
        let pool = gw.pool.clone();
        let user = gw.user;
        async move {
            let id = Uuid::new_v4();
            let ext = format!("agent:{id}");
            let conv = load_or_create_conversation(&pool, "chan", "conv")
                .await
                .unwrap();
            let nt = task::NewTask {
                scope_from: None,
                budget: None,
                max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                chain_depth: 0,
                source: "agent",
                id: Some(id),
                global_cap: Some(100),
                capability: "general",
                external_id: &ext,
                principal: PrincipalId(user),
                channel_instance: "chan",
                conversation_ref: "conv",
                conversation_id: conv.0,
                origin_turn_id: "turn-1",
                description: &format!("child {n}"),
                deadline_seconds: 604_800,
                refuse: None,
                origin_tool: Some(task::AGENT_ORIGIN_TOOL),
                parent: Some(task::ParentLink {
                    id: parent,
                    capability: "echo",
                    max_children: 10,
                    max_nested_calls: 100,
                    min_remaining_secs: 30,
                    scope: task::ScopeStart::Inherit { required: false },
                }),
            };
            match task::create_task_supervised(&pool, &nt, None, None)
                .await
                .unwrap()
            {
                task::CreateOutcome::Created(row) => row,
                other => panic!("expected Created, got {other:?}"),
            }
        }
    };
    let old = row_of(&gw, parent).await.deadline_at;
    let first = start(1).await;
    assert_eq!(first.deadline_at, old, "a child is clamped to its parent");
    assert_eq!(extend(&gw, "parent", 7200).await.0, 200);
    let new = row_of(&gw, parent).await.deadline_at;
    assert!(new > old);
    assert_eq!(
        row_of(&gw, first.id).await.deadline_at,
        old,
        "a running child keeps its clamp"
    );
    assert_eq!(
        start(2).await.deadline_at,
        new,
        "a new child uses the new deadline"
    );
}

#[tokio::test]
async fn a_remint_after_an_extension_lasts_to_the_new_deadline() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '10 minutes' WHERE id = $1")
        .bind(id.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let mint = || async {
        let (s, b, _) = post_body(&gw, "/v1/tasks/t-1/delegation", Some(&gw.svc_token), "{}").await;
        assert_eq!(s, 200, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        v["expires_in_seconds"].as_u64().unwrap()
    };
    let short = mint().await;
    assert!(short <= 600, "{short}");
    assert_eq!(extend(&gw, "t-1", 3600).await.0, 200);
    assert_eq!(mint().await, 900, "more than 15 minutes remain");
}

#[tokio::test]
async fn two_replicas_extend_the_same_task_at_once() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let created = row_of(&gw, id).await.created_at;
    let other = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(gw.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let a = task::extend_deadline(&gw.pool, id, 7200);
    let b = task::extend_deadline(&other, id, 9000);
    let http = extend(&gw, "t-1", 8000);
    let (a, b, (hs, hb)) = tokio::join!(a, b, http);
    let final_deadline = row_of(&gw, id).await.deadline_at;
    assert_eq!(
        final_deadline,
        created + chrono::Duration::seconds(9000),
        "the larger value wins"
    );
    for (n, out) in [(7200, a.unwrap()), (9000, b.unwrap())] {
        match out {
            task::ExtendOutcome::Extended(row) => {
                assert!(row.deadline_at == created + chrono::Duration::seconds(n));
            }
            task::ExtendOutcome::Earlier => assert!(n < 9000),
            task::ExtendOutcome::NotLive => panic!("a live task is never NotLive"),
        }
    }
    match hs {
        200 => {
            let v: Value = serde_json::from_str(&hb).unwrap();
            let got: chrono::DateTime<chrono::Utc> =
                v["deadline_at"].as_str().unwrap().parse().unwrap();
            assert_eq!(got, created + chrono::Duration::seconds(8000));
        }
        400 => assert_eq!(gateway_code(&hb), "invalid_deadline"),
        other => panic!("{other}: {hb}"),
    }
}

#[tokio::test]
async fn extend_audits_at_most_one_row_per_task_per_minute_and_still_applies_each() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let created = row_of(&gw, id).await.created_at;
    assert_eq!(extend(&gw, "t-1", 7200).await.0, 200);
    assert_eq!(extend(&gw, "t-1", 7300).await.0, 200);
    assert_eq!(
        extension_audits(&gw).await,
        1,
        "the second extension writes no row"
    );
    assert_eq!(
        row_of(&gw, id).await.deadline_at,
        created + chrono::Duration::seconds(7300),
        "but it applied"
    );
    // Another task has its own slot.
    new_task(&gw, "echo", "t-2").await;
    assert_eq!(extend(&gw, "t-2", 7200).await.0, 200);
    assert_eq!(extension_audits(&gw).await, 2);
}

#[tokio::test]
async fn extend_is_409_when_the_user_is_disabled_or_lost_the_capability_grant() {
    let gw = world().await;
    let id = new_task(&gw, "echo", "t-1").await;
    let before = row_of(&gw, id).await.deadline_at;
    // Control: the user is active and holds the grant, so the call would succeed.
    // A disabled user.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = extend(&gw, "t-1", 7200).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (409, "task_not_running"),
        "{b}"
    );
    assert_eq!(
        row_of(&gw, id).await.deadline_at,
        before,
        "disabled: unchanged"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    // The grant removed.
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(gw.user.to_string())
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = extend(&gw, "t-1", 7200).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (409, "task_not_running"),
        "{b}"
    );
    assert_eq!(
        row_of(&gw, id).await.deadline_at,
        before,
        "no grant: unchanged"
    );
    assert_eq!(extension_audits(&gw).await, 0);
}

#[tokio::test]
async fn an_erased_task_id_answers_the_one_empty_404_on_every_task_route() {
    let gw = world().await;
    let erased = new_task(&gw, "echo", "erased-one").await;
    task::admin_cancel_task(&gw.pool, erased, PrincipalId(gw.user))
        .await
        .unwrap();
    sqlx::query("UPDATE task SET cancelled_by = 'system:principal_erased' WHERE id = $1")
        .bind(erased.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    // A completed erased row too: `complete` used to answer 200 already_completed for it.
    let done = new_task(&gw, "echo", "erased-done").await;
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        "erased-done",
        &json!([{"type": "text", "text": "x"}]),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE task SET conversation_ref = 'erased:principal' WHERE id = $1")
        .bind(done.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let pairs = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<(String, Vec<u8>)> = h
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
            .filter(|(k, _)| k != "date")
            .collect();
        n.sort();
        n
    };
    let mut seen = Vec::new();
    for ext in ["erased-one", "erased-done", "never-existed"] {
        let t = Some(gw.svc_token.as_str());
        let mut outs = vec![send(&gw, "GET", &format!("/v1/tasks/{ext}"), t).await];
        for (route, body) in [
            ("extend", r#"{"deadline_seconds": 7200}"#),
            ("complete", r#"{"content": [], "isError": false}"#),
            ("progress", r#"{"note": "halfway"}"#),
            ("delegation", "{}"),
            ("cancel", r#"{"reason": "x"}"#),
        ] {
            outs.push(post_body(&gw, &format!("/v1/tasks/{ext}/{route}"), t, body).await);
        }
        for (i, (s, b, h)) in outs.into_iter().enumerate() {
            assert_eq!((s, b.as_str()), (404, ""), "{ext} route {i}");
            seen.push(pairs(&h));
        }
        let probes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny'",
        )
        .fetch_one(&gw.pool)
        .await
        .unwrap();
        assert_eq!(probes, 1, "one shared probe row after {ext}");
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
}

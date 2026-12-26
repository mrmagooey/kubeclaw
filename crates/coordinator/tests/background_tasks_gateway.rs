//! G5b task endpoints (docs/specs/2026-10-06-v2-background-tasks.md §7, §14.2): the real gateway router
//! over a real Postgres, driven over HTTP. The capability is `echo` (declares tasks + llm), its service
//! principal `svc:echo` holds the service token.
mod common;
use common::{create_task_row, gateway_code};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, TaskId, TaskStatus};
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
    state: Arc<GatewayState>,
    user: Uuid,
    svc: Uuid,
    svc_token: String,
    _g: Option<kubeclaw_test_support::Guard>,
}

fn config() -> GatewayConfig {
    GatewayConfig::from_lookup(|_| None)
        .unwrap()
        .with_default_model("m")
}

async fn start_on(
    pool: PgPool,
    g: Option<kubeclaw_test_support::Guard>,
    completions: Option<usize>,
    upstream: &str,
) -> Gw {
    let ring = KeyRing::generate("k1");
    let mut state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        config(),
        upstream,
    )
    .unwrap();
    if let Some(n) = completions {
        state = state.with_max_concurrent_completions(n);
    }
    let state = Arc::new(state);
    // An unwired gateway withholds every completion (fail closed); these tests are about the completion protocol, not the rules.
    state.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        addr,
        pool,
        ring,
        state,
        user: Uuid::nil(),
        svc: Uuid::nil(),
        svc_token: String::new(),
        _g: g,
    }
}

fn svc_claims(svc: Uuid, capability: &str, epoch: i32) -> DelegationClaims {
    DelegationClaims { tree: None, cid: None,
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
        .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp")).bind(&uses).execute(pool).await.unwrap();
}

/// `echo` (tasks + llm) with `svc:echo`, a human `u` on channel `chan`, conversation `conv`.
async fn world(completions: Option<usize>) -> Gw {
    world_with(completions, "http://127.0.0.1:1").await
}

/// `world` with an explicit LLM upstream (the broker base URL the gateway forwards to).
async fn world_with(completions: Option<usize>, upstream: &str) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut gw = start_on(pool.clone(), Some(g), completions, upstream).await;
    common::insert_channel(&pool, "chan").await;
    gw.user = insert_user(&pool, "u", "human").await;
    gw.svc = insert_user(&pool, "svc:echo", "service").await;
    insert_capability(&pool, "echo", json!({"tasks": true, "llm": true})).await;
    common::grant_role(
        &pool,
        "user",
        &gw.user.to_string(),
        "invoke",
        "llm:messages",
    )
    .await;
    common::grant_role(&pool, "channel_instance", "chan", "invoke", "llm:messages").await;
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    gw.svc_token = gw
        .ring
        .mint_delegation(&svc_claims(gw.svc, "echo", 0), Duration::from_secs(3600))
        .unwrap();
    gw
}

/// A running task of `capability` for the gateway's human user (the shared `common::create_task_row`).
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

async fn post(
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

async fn complete(gw: &Gw, token: &str, ext: &str, body: &Value) -> (u16, String) {
    let (s, b, _) = post(
        gw,
        &format!("/v1/tasks/{ext}/complete"),
        Some(token),
        &body.to_string(),
    )
    .await;
    (s, b)
}

fn ok_body(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": false})
}

async fn row(gw: &Gw, id: TaskId) -> task::TaskRow {
    task::get_task(&gw.pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_completion_is_202_after_the_durable_write_and_the_first_result_wins() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "Scan-1").await;
    let (s, b) = complete(&gw, &gw.svc_token, "scan-1", &ok_body("first")).await;
    assert_eq!(s, 202, "{b}");
    assert_eq!(
        serde_json::from_str::<Value>(&b).unwrap(),
        json!({"status": "accepted", "task_id": id.0.to_string()})
    );
    // The 202 was sent after the commit: the row is already completed with the result.
    let r = row(&gw, id).await;
    assert_eq!(
        (r.status, r.result_preview.as_deref(), r.delivery),
        (
            TaskStatus::Completed,
            Some("first"),
            task::DeliveryStatus::Pending
        )
    );
    // A repeat (a retried POST) with a DIFFERENT body: 200, the first result stays (mutation 23).
    let (s, b) = complete(&gw, &gw.svc_token, "scan-1", &ok_body("SECOND")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        serde_json::from_str::<Value>(&b).unwrap()["status"],
        "already_completed"
    );
    assert_eq!(row(&gw, id).await.result_preview.as_deref(), Some("first"));
    // isError => failed.
    let f = new_task(&gw, "echo", "failing").await;
    let (s, _) = complete(
        &gw,
        &gw.svc_token,
        "failing",
        &json!({"content": [], "isError": true}),
    )
    .await;
    assert_eq!((s, row(&gw, f).await.status), (202, TaskStatus::Failed));
    // The audit trail carries the task resource (R9).
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND via = 'capability:echo' AND reason LIKE 'task completed by capability echo%'")
        .bind(format!("task:{}", id.0)).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        audit, 1,
        "only the accepted completion is audited, not the repeat"
    );
}

#[tokio::test]
async fn a_completion_after_cancel_timeout_or_the_deadline_is_a_final_409_and_stores_nothing() {
    let gw = world(None).await;
    let cancelled = new_task(&gw, "echo", "cancelled").await;
    task::admin_cancel_task(&gw.pool, cancelled, PrincipalId(gw.user))
        .await
        .unwrap();
    let timed_out = new_task(&gw, "echo", "timed-out").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(timed_out.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    task::timeout_overdue(&gw.pool, 10).await.unwrap();
    let late = new_task(&gw, "echo", "late").await; // deadline passed, sweeper NOT run (R12)
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(late.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    for (ext, id, expect) in [
        ("cancelled", cancelled, TaskStatus::Cancelled),
        ("timed-out", timed_out, TaskStatus::TimedOut),
        ("late", late, TaskStatus::TimedOut),
    ] {
        let (s, b) = complete(&gw, &gw.svc_token, ext, &ok_body("too late")).await;
        assert_eq!(s, 409, "{ext}: {b}");
        assert_eq!(gateway_code(&b), "task_not_running", "{ext}");
        let r = row(&gw, id).await;
        assert_eq!(
            (r.status, r.result_preview.is_some()),
            (expect, false),
            "{ext}: no result was stored"
        );
    }
    // Positive control: a running task accepts the same body.
    new_task(&gw, "echo", "running").await;
    assert_eq!(
        complete(&gw, &gw.svc_token, "running", &ok_body("fine"))
            .await
            .0,
        202
    );
}

/// Mutation 1: authority is a lookup key. Another capability's id and an unknown id are the SAME empty 404.
#[tokio::test]
async fn another_capabilitys_task_id_is_an_empty_404_identical_to_an_unknown_id() {
    let gw = world(None).await;
    insert_capability(&gw.pool, "other", json!({"tasks": true})).await;
    let other_svc = insert_user(&gw.pool, "svc:other", "service").await;
    let other_token = gw
        .ring
        .mint_delegation(
            &svc_claims(other_svc, "other", 0),
            Duration::from_secs(3600),
        )
        .unwrap();
    let id = new_task(&gw, "echo", "echo-task").await;
    let (s_other, body_other, h_other) = post(
        &gw,
        "/v1/tasks/echo-task/complete",
        Some(&other_token),
        &ok_body("x").to_string(),
    )
    .await;
    let (s_unknown, body_unknown, h_unknown) = post(
        &gw,
        "/v1/tasks/never-existed/complete",
        Some(&other_token),
        &ok_body("x").to_string(),
    )
    .await;
    assert_eq!((s_other, s_unknown), (404, 404));
    assert_eq!(
        (body_other.as_str(), body_unknown.as_str()),
        ("", ""),
        "empty bodies"
    );
    let names = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<String> = h
            .keys()
            .map(|k| k.as_str().to_string())
            .filter(|k| k != "date")
            .collect();
        n.sort();
        n
    };
    assert_eq!(
        names(&h_other),
        names(&h_unknown),
        "no header distinguishes the two"
    );
    // The delegation route says the same thing.
    let (s, b, _) = post(
        &gw,
        "/v1/tasks/echo-task/delegation",
        Some(&other_token),
        "",
    )
    .await;
    assert_eq!((s, b.as_str()), (404, ""));
    assert_eq!(
        row(&gw, id).await.status,
        TaskStatus::Running,
        "the other capability changed nothing"
    );
    // Positive control: the owner completes it.
    assert_eq!(
        complete(&gw, &gw.svc_token, "echo-task", &ok_body("mine"))
            .await
            .0,
        202
    );
    // The probes are audited under the PROBER's own bucket, rate-limited to ONE row per capability per minute (three
    // probes above), and never under the probed task's trail.
    let probes: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:other' AND verdict = 'deny' AND via = 'capability:other'")
        .fetch_one(&gw.pool).await.unwrap();
    assert_eq!(probes, 1, "one probe row per capability per minute");
    let polluted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny'",
    )
    .bind(format!("task:{}", id.0))
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(
        polluted, 0,
        "a foreign probe cannot write into the task's own trail"
    );
    let by_name: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'task:echo-task' AND verdict = 'deny'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(by_name, 0, "nor under the probed external id");
}

#[tokio::test]
async fn fifty_unknown_id_probes_write_at_most_one_audit_row_for_the_capability() {
    let gw = world(None).await;
    for i in 0..50 {
        let (s, b, _) = post(
            &gw,
            &format!("/v1/tasks/unknown-{i}/complete"),
            Some(&gw.svc_token),
            &ok_body("x").to_string(),
        )
        .await;
        assert_eq!((s, b.as_str()), (404, ""), "probe {i}");
    }
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(
        rows, 1,
        "one probe row per capability per minute, 50 probes"
    );
}

/// Final fix C: every refusal BEFORE the task row is found (wrong kind, unknown via, not declared, disabled or
/// revoked principal) is audited under the caller's own `task-probe:<capability>` bucket, never under
/// `task:<id>` where `<id>` is attacker-chosen (it may be another task's UUID).
#[tokio::test]
async fn pre_lookup_refusals_never_write_into_a_task_trail_chosen_by_the_caller() {
    let gw = world(None).await;
    let victim = new_task(&gw, "echo", "victim").await;
    let victim_path = format!("/v1/tasks/{}/complete", victim.0);
    let body = ok_body("x").to_string();
    let turn = gw
        .ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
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
    let bad_via = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                via: "tool:echo".into(),
                ..svc_claims(gw.svc, "echo", 0)
            },
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(post(&gw, &victim_path, Some(&turn), &body).await.0, 403);
    assert_eq!(post(&gw, &victim_path, Some(&bad_via), &body).await.0, 403);
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post(&gw, &victim_path, Some(&gw.svc_token), &body).await.0,
        403,
        "not_declared"
    );
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post(&gw, &victim_path, Some(&gw.svc_token), &body).await.0,
        403,
        "principal_disabled"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active', token_epoch = 1 WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post(&gw, &victim_path, Some(&gw.svc_token), &body).await.0,
        401,
        "token_revoked"
    );
    let in_trail: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource LIKE 'task:%' AND verdict = 'deny'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(in_trail, 0, "no deny row in any task:<id> trail");
    // (the non-capability `via` has no capability to name: its bucket is the signed `via` itself.)
    let unknown_via: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:tool:echo' AND reason = 'via_unknown'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(unknown_via, 1);
    let mut reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny' ORDER BY reason",
    )
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    reasons.sort();
    assert_eq!(
        reasons,
        [
            "not_declared",
            "principal_disabled",
            "token_revoked",
            "wrong_kind"
        ],
        "attributed to the caller's own bucket"
    );
}

#[tokio::test]
async fn only_the_capabilitys_own_live_service_token_may_call_the_task_routes() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "t-1").await;
    let path = "/v1/tasks/t-1/complete";
    let body = ok_body("x").to_string();
    assert_eq!(post(&gw, path, None, &body).await.0, 401, "no token");
    assert_eq!(post(&gw, path, Some("garbage"), &body).await.0, 401);
    // A turn-mode or task-mode token is the wrong kind.
    let turn = gw
        .ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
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
    let task_tok = gw
        .ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    for (what, t) in [("turn", turn), ("task", task_tok)] {
        let (s, b, _) = post(&gw, path, Some(&t), &body).await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (403, "wrong_kind"),
            "{what}: {b}"
        );
    }
    // A service token whose `via` is not a capability.
    let bad_via = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                via: "tool:echo".into(),
                ..svc_claims(gw.svc, "echo", 0)
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let (s, b, _) = post(&gw, path, Some(&bad_via), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "via_unknown"));
    // uses.tasks removed: not_declared (positive control further down: re-declared works).
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post(&gw, path, Some(&gw.svc_token), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    // A disabled service principal and a revoked (rotated) token.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post(&gw, path, Some(&gw.svc_token), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active', token_epoch = 1 WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post(&gw, path, Some(&gw.svc_token), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (401, "token_revoked"));
    // A capability that no longer exists.
    let fresh = gw
        .ring
        .mint_delegation(&svc_claims(gw.svc, "echo", 1), Duration::from_secs(60))
        .unwrap();
    assert_eq!(
        post(&gw, path, Some(&fresh), &body).await.0,
        202,
        "positive control: the current token works"
    );
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post(&gw, "/v1/tasks/t-2/complete", Some(&fresh), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "via_unknown"));
    // x-api-key carries the same token (the stock SDK header).
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/tasks/nope/complete", gw.addr))
        .header("x-api-key", &fresh)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        403,
        "x-api-key is read like x-kubeclaw-delegation"
    );
}

#[tokio::test]
async fn untrusted_input_is_validated_before_any_database_access() {
    // A gateway whose database is UNREACHABLE: a validation answer proves no query ran.
    // A 1 s acquire timeout: the default 30 s would outlive the test's own hang guard.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy("postgres://u@127.0.0.1:1/none")
        .unwrap();
    let mut gw = start_on(pool, None, None, "http://127.0.0.1:1").await;
    gw.svc = Uuid::new_v4();
    let token = gw
        .ring
        .mint_delegation(&svc_claims(gw.svc, "echo", 0), Duration::from_secs(60))
        .unwrap();
    let good = ok_body("x").to_string();
    for (what, ext) in [
        ("a percent-decoded slash", "a%2Fb".to_string()),
        ("a leading dot", ".x".to_string()),
        ("a space", "a%20b".to_string()),
        ("non-ASCII", "%C3%A9".to_string()),
        ("129 characters", "a".repeat(129)),
        ("a leading dash", "-x".to_string()),
    ] {
        let (s, b, _) = post(
            &gw,
            &format!("/v1/tasks/{ext}/complete"),
            Some(&token),
            &good,
        )
        .await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (400, "invalid_request_error"),
            "{what}: {b}"
        );
        let (s, _, _) = post(
            &gw,
            &format!("/v1/tasks/{ext}/delegation"),
            Some(&token),
            "",
        )
        .await;
        assert_eq!(s, 400, "{what} on the delegation route");
    }
    // (C9: the body cases moved to `completion_body_validation_runs_after_authority_and_before_the_write`: authority and the task row are
    // now read BEFORE the permit and the body, so they need a reachable database.)
    // Positive control: the SAME well-formed request proceeds to the database, which is down: a 5xx, not a 4xx.
    let (s, _, _) = post(&gw, "/v1/tasks/ok-id/complete", Some(&token), &good).await;
    assert_eq!(
        s, 500,
        "a failed measurement is a 500, never a plausible 404/409"
    );
}

#[tokio::test]
async fn the_completion_body_limits_413() {
    let gw = world(None).await;
    new_task(&gw, "echo", "big").await;
    // Declared over the 24 MiB cap: refused without reading a byte.
    let raw = raw_http(gw.addr, &format!(
        "POST /v1/tasks/big/complete HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        gw.svc_token, kubeclaw_coordinator::gateway::tasks::COMPLETE_BODY_CAP_BYTES + 1)).await;
    assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    // Under the cap but over 16 MiB decoded: 413, and the task is still running.
    let big = json!({"content": [{"type": "image", "mimeType": "image/png", "data": "A".repeat(23_000_000)}]});
    let (s, b) = complete(&gw, &gw.svc_token, "big", &big).await;
    assert_eq!((s, gateway_code(&b).as_str()), (413, "request_too_large"));
    // Positive control: a body just under the decoded limit is accepted.
    let ok = json!({"content": [{"type": "image", "mimeType": "image/png", "data": "A".repeat(20_000_000)}]});
    assert_eq!(complete(&gw, &gw.svc_token, "big", &ok).await.0, 202);
}

#[tokio::test]
async fn a_second_concurrent_completion_is_429_until_the_first_finishes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world(Some(1)).await; // completion semaphore of ONE
    new_task(&gw, "echo", "first").await;
    new_task(&gw, "echo", "second").await;
    let body = ok_body("x").to_string();
    // A holds the permit: headers + half of the body sent, the rest withheld.
    let mut a = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    let head = format!(
        "POST /v1/tasks/first/complete HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        gw.svc_token, body.len());
    a.write_all(head.as_bytes()).await.unwrap();
    a.write_all(&body.as_bytes()[..5]).await.unwrap();
    // Deterministic: wait (yielding, under a hang guard) until the server holds A's permit.
    tokio::time::timeout(HANG, async {
        while gw.state.completion_permits_available() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first completion never took its permit");
    let (s, b) = complete(&gw, &gw.svc_token, "second", &ok_body("y")).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (429, "concurrency_cap"),
        "{b}"
    );
    assert_eq!(
        row(
            &gw,
            task::find_by_external_id(&gw.pool, "capability", "echo", "second")
                .await
                .unwrap()
                .unwrap()
                .id
        )
        .await
        .status,
        TaskStatus::Running
    );
    // Finish A: it is a 202 (positive control), and then the permit is free again.
    a.write_all(&body.as_bytes()[5..]).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(HANG, a.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out).starts_with("HTTP/1.1 202"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert_eq!(
        complete(&gw, &gw.svc_token, "second", &ok_body("y"))
            .await
            .0,
        202
    );
}

/// An unauthenticated peer never holds a completion permit nor forces a body read: it is answered 401 at once,
/// while its (stalled, declared-large) body is never read.
#[tokio::test]
async fn an_unauthenticated_stalled_body_takes_no_completion_permit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world(None).await;
    new_task(&gw, "echo", "legit").await;
    let before = gw.state.completion_permits_available();
    assert!(before >= 4, "the production semaphore is 4 wide");
    let mut held = Vec::new();
    // More stalled connections than there are permits: no token, a garbage token.
    for token in [
        None,
        Some("garbage"),
        None,
        Some("garbage"),
        None,
        Some("garbage"),
    ] {
        let mut c = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
        let auth = token
            .map(|t| format!("x-kubeclaw-delegation: {t}\r\n"))
            .unwrap_or_default();
        let head = format!(
            "POST /v1/tasks/legit/complete HTTP/1.1\r\nhost: x\r\n{auth}content-type: application/json\r\ncontent-length: 1000000\r\n\r\n{{\"cont"
        );
        c.write_all(head.as_bytes()).await.unwrap();
        // The refusal arrives although the body is withheld: nothing waited for it.
        let mut buf = vec![0u8; 12];
        tokio::time::timeout(HANG, c.read_exact(&mut buf))
            .await
            .expect("answered without the body")
            .unwrap();
        assert_eq!(&buf[..], b"HTTP/1.1 401", "unauthenticated is 401");
        assert_eq!(
            gw.state.completion_permits_available(),
            before,
            "no permit was taken"
        );
        held.push(c);
    }
    // Positive control: a legitimate completion still succeeds while the stalled connections stay open.
    assert_eq!(
        complete(&gw, &gw.svc_token, "legit", &ok_body("fine"))
            .await
            .0,
        202
    );
    drop(held);
}

/// Final fix G (Task 4): a token that is not a capability's service token (a turn token every capability holds, a
/// non-capability `via`) is refused BEFORE the completion permit and the body read.
#[tokio::test]
async fn a_wrong_kind_or_via_token_takes_no_completion_permit_and_forces_no_body_read() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world(None).await;
    new_task(&gw, "echo", "legit").await;
    let before = gw.state.completion_permits_available();
    let turn = gw
        .ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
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
    let bad_via = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                via: "tool:echo".into(),
                ..svc_claims(gw.svc, "echo", 0)
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let mut held = Vec::new();
    for (token, status) in [
        (&turn, "HTTP/1.1 403"),
        (&bad_via, "HTTP/1.1 403"),
        (&turn, "HTTP/1.1 403"),
        (&bad_via, "HTTP/1.1 403"),
        (&turn, "HTTP/1.1 403"),
        (&bad_via, "HTTP/1.1 403"),
    ] {
        let mut c = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
        let head = format!(
            "POST /v1/tasks/legit/complete HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {token}\r\ncontent-type: application/json\r\ncontent-length: 1000000\r\n\r\n{{\"cont"
        );
        c.write_all(head.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 12];
        tokio::time::timeout(HANG, c.read_exact(&mut buf))
            .await
            .expect("answered without the body")
            .unwrap();
        assert_eq!(&buf[..], status.as_bytes());
        assert_eq!(
            gw.state.completion_permits_available(),
            before,
            "no permit was taken"
        );
        held.push(c);
    }
    assert_eq!(
        complete(&gw, &gw.svc_token, "legit", &ok_body("fine"))
            .await
            .0,
        202,
        "positive control: the real service token still completes"
    );
    drop(held);
}

#[tokio::test]
async fn a_task_delegation_is_minted_with_the_exact_claims_clamped_to_the_deadline() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "deleg").await;
    let (s, b, h) = post(&gw, "/v1/tasks/deleg/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(h.get("cache-control").unwrap(), "no-store");
    let v: Value = serde_json::from_str(&b).unwrap();
    let claims = gw
        .ring
        .verify_delegation(v["delegation"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        (
            claims.mode,
            claims.sub.as_str(),
            claims.via.as_str(),
            claims.task_id.as_deref(),
            claims.depth
        ),
        (
            DelegationMode::Task,
            gw.user.to_string().as_str(),
            "capability:echo",
            Some(id.0.to_string().as_str()),
            1
        )
    );
    assert_eq!(
        (
            claims.channel_instance.as_deref(),
            claims.conversation_ref.as_deref(),
            claims.turn_id,
            claims.epoch
        ),
        (Some("chan"), Some("conv"), None, Some(0))
    );
    assert!(v["expires_in_seconds"].as_u64().unwrap() <= 900);
    // A task whose deadline is 3 seconds away: the token cannot outlive it (mutation 4).
    let short = new_task(&gw, "echo", "short").await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '3 seconds' WHERE id = $1")
        .bind(short.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let deadline = row(&gw, short).await.deadline_at;
    let (s, b, _) = post(&gw, "/v1/tasks/short/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert!(v["expires_in_seconds"].as_u64().unwrap() <= 3, "{v}");
    let exp = exp_of(v["delegation"].as_str().unwrap());
    assert!(
        exp <= deadline.timestamp(),
        "exp {exp} must not be later than the deadline {}",
        deadline.timestamp()
    );
    // The mint is audited under the task resource.
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'task delegation minted' AND via = 'capability:echo'")
        .bind(format!("task:{}", id.0)).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn a_budgeted_capability_task_token_carries_its_own_id_as_tree() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "budgeted").await;
    sqlx::query("UPDATE task SET budget_tokens = 1000 WHERE id = $1").bind(id.0).execute(&gw.pool).await.unwrap();
    let (s, b, _) = post(&gw, "/v1/tasks/budgeted/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let claims = gw.ring.verify_delegation(v["delegation"].as_str().unwrap()).unwrap();
    assert_eq!(claims.tree, Some(id.0.to_string()));
    assert_eq!(claims.task_id, Some(id.0.to_string()));
}

#[tokio::test]
async fn an_unbudgeted_capability_task_token_carries_none() {
    let gw = world(None).await;
    new_task(&gw, "echo", "plain").await;
    let (s, b, _) = post(&gw, "/v1/tasks/plain/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let claims = gw.ring.verify_delegation(v["delegation"].as_str().unwrap()).unwrap();
    assert_eq!(claims.tree, None);
}

#[tokio::test]
async fn the_delegation_response_shows_budget_and_spent() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "shown").await;
    sqlx::query("UPDATE task SET budget_tokens = 1000, spent_tokens = 40, spent_cost_microusd = 6 WHERE id = $1")
        .bind(id.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = post(&gw, "/v1/tasks/shown/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["budget"], json!({"tokens": 1000, "cost_microusd": null}));
    assert_eq!(v["spent"], json!({"tokens": 40, "cost_microusd": 6}));
    new_task(&gw, "echo", "unshown").await;
    let (s, b, _) = post(&gw, "/v1/tasks/unshown/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert!(v["budget"].is_null() && v["spent"].is_null(), "{v}");
    assert!(v.as_object().unwrap().contains_key("budget") && v.as_object().unwrap().contains_key("spent"));
}

/// C8: a guard's own service token -> task delegation must not reset the guard hop chain.
#[tokio::test]
async fn a_task_delegation_minted_from_a_hops_carrying_service_token_keeps_the_hops() {
    let gw = world(None).await;
    new_task(&gw, "echo", "hops").await;
    let mut c = svc_claims(gw.svc, "echo", 0);
    c.guard_hops = Some(2);
    let hops_token = gw.ring.mint_delegation(&c, Duration::from_secs(3600)).unwrap();
    let hops_of = |b: &str| gw.ring.verify_delegation(serde_json::from_str::<Value>(b).unwrap()["delegation"].as_str().unwrap()).unwrap().guard_hops;
    let (s, b, _) = post(&gw, "/v1/tasks/hops/delegation", Some(&hops_token), "").await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(hops_of(&b), Some(2), "the task delegation inherits the chain");
    // twin: the plain service token yields no claim
    let (s, b, _) = post(&gw, "/v1/tasks/hops/delegation", Some(&gw.svc_token), "").await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(hops_of(&b), None);
}

#[tokio::test]
async fn a_task_delegation_is_refused_unless_the_task_is_running_and_before_its_deadline() {
    let gw = world(None).await;
    let cancelled = new_task(&gw, "echo", "c").await;
    task::admin_cancel_task(&gw.pool, cancelled, PrincipalId(gw.user))
        .await
        .unwrap();
    new_task(&gw, "echo", "d").await;
    task::complete_task(&gw.pool, "capability", "echo", "d", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    let past = new_task(&gw, "echo", "p").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(past.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    for ext in ["c", "d", "p"] {
        let (s, b, _) = post(
            &gw,
            &format!("/v1/tasks/{ext}/delegation"),
            Some(&gw.svc_token),
            "",
        )
        .await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (409, "task_not_running"),
            "{ext}: {b}"
        );
    }
    new_task(&gw, "echo", "ok").await;
    assert_eq!(
        post(&gw, "/v1/tasks/ok/delegation", Some(&gw.svc_token), "")
            .await
            .0,
        200,
        "positive control"
    );
}

/// End to end inside the gateway: mint, use, cancel, refused.
/// Final fix D: a task delegation also needs its capability's SERVICE principal (`svc:<capability>`) to be active
/// and its token epoch current, at every admission: disabling or rotating the principal stops the outstanding
/// delegations at once (no waiting for the 15-minute expiry).
#[tokio::test]
async fn a_disabled_or_rotated_service_principal_stops_its_outstanding_task_delegations() {
    let upstream = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "application/json",
        ))
        .mount(&upstream)
        .await;
    let gw = world_with(None, &upstream.uri()).await;
    new_task(&gw, "echo", "svc-gate").await;
    let (_, b, _) = post(
        &gw,
        "/v1/tasks/svc-gate/delegation",
        Some(&gw.svc_token),
        "",
    )
    .await;
    let token = serde_json::from_str::<Value>(&b).unwrap()["delegation"]
        .as_str()
        .unwrap()
        .to_string();
    let claims = gw.ring.verify_delegation(&token).unwrap();
    assert_eq!(
        claims.epoch,
        Some(0),
        "the delegation carries the service principal's epoch at mint"
    );
    let llm = || {
        let (addr, t) = (gw.addr, token.clone());
        async move {
            let r = reqwest::Client::new()
                .post(format!("http://{addr}/v1/messages"))
                .header("x-api-key", t)
                .json(&json!({"model": "m", "max_tokens": 5, "messages": []}))
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    assert_eq!(llm().await.0, 200, "positive control: admitted");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = llm().await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (403, "principal_disabled"),
        "{b}"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(llm().await.0, 200, "re-enabled: admitted again");
    // Rotation (epoch bump) revokes the outstanding delegation, not only the service token.
    sqlx::query(r#"UPDATE "user" SET token_epoch = 1 WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = llm().await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (401, "token_revoked"),
        "{b}"
    );
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        2,
        "the refused calls never reached the upstream"
    );
    // A capability whose service principal is gone is refused too (fail closed).
    sqlx::query(r#"UPDATE "user" SET token_epoch = 0 WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(llm().await.0, 403, "no svc:echo principal: refused");
}

#[tokio::test]
async fn the_minted_delegation_is_admitted_to_the_llm_route_and_dies_with_the_task() {
    // A mock LLM upstream so the admitted call really succeeds (a 200) and the upstream's call count is observable.
    let upstream = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "application/json",
        ))
        .mount(&upstream)
        .await;
    let gw = world_with(None, &upstream.uri()).await;
    let id = new_task(&gw, "echo", "e2e").await;
    let (_, b, _) = post(&gw, "/v1/tasks/e2e/delegation", Some(&gw.svc_token), "").await;
    let token = serde_json::from_str::<Value>(&b).unwrap()["delegation"]
        .as_str()
        .unwrap()
        .to_string();
    let llm = |t: String| {
        let addr = gw.addr;
        async move {
            let r = reqwest::Client::new()
                .post(format!("http://{addr}/v1/messages"))
                .header("x-api-key", t)
                .json(&json!({"model": "m", "max_tokens": 5, "messages": []}))
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let (s, b) = llm(token.clone()).await;
    assert_eq!(s, 200, "a running task's delegation reaches the LLM: {b}");
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        1,
        "the upstream saw exactly the admitted call"
    );
    task::admin_cancel_task(&gw.pool, id, PrincipalId(gw.user))
        .await
        .unwrap();
    let (s, b) = llm(token).await;
    assert_eq!((s, gateway_code(&b).as_str()), (401, "task_ended"), "{b}");
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        1,
        "the refused call never reached the upstream"
    );
}

async fn raw_http(addr: std::net::SocketAddr, head: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let _ = sock.write_all(head.as_bytes()).await;
    let mut out = Vec::new();
    let _ = tokio::time::timeout(HANG, sock.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).to_string()
}

fn exp_of(token: &str) -> i64 {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let payload = URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    serde_json::from_slice::<Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap()
}

// ---- task progress (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md 4.5) ----

fn progress_path(ext: &str) -> String {
    format!("/v1/tasks/{ext}/progress")
}

async fn progress(
    gw: &Gw,
    token: &str,
    ext: &str,
    body: &Value,
) -> (u16, String, reqwest::header::HeaderMap) {
    post(gw, &progress_path(ext), Some(token), &body.to_string()).await
}

async fn age_progress(gw: &Gw, id: TaskId) {
    sqlx::query("UPDATE task SET progress_at = now() - interval '11 seconds' WHERE id = $1")
        .bind(id.0)
        .execute(&gw.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn progress_records_a_note_and_answers_200_recorded() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "t-1").await;
    let (s, b, _) = progress(
        &gw,
        &gw.svc_token,
        "t-1",
        &json!({"note": "  indexing 3 of 12  "}),
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        serde_json::from_str::<Value>(&b).unwrap(),
        json!({"status": "recorded", "task_id": id.0.to_string()})
    );
    let r = row(&gw, id).await;
    assert_eq!(
        r.progress_note.as_deref(),
        Some("indexing 3 of 12"),
        "stored trimmed (G11)"
    );
    assert!(r.progress_at.is_some());
}

#[tokio::test]
async fn progress_bad_bodies_are_400_with_the_exact_texts() {
    let gw = world(None).await;
    new_task(&gw, "echo", "t-1").await;
    let path = progress_path("t-1");
    let want = |m: &str| (400, m.to_string());
    for (body, text) in [
        (
            r#"{"note":"a","note":"b"}"#,
            "invalid_request_error: duplicate keys in the request body",
        ),
        ("nope", "invalid_request_error: body is not valid JSON"),
        ("[1]", "invalid_request_error: body must be a JSON object"),
        (
            r#"{"note":5}"#,
            "invalid_request_error: note must be a string",
        ),
        (
            r#"{"note":""}"#,
            "invalid_request_error: note must be 1 to 200 characters with no control characters",
        ),
    ] {
        let (s, b, _) = post(&gw, &path, Some(&gw.svc_token), body).await;
        let msg = serde_json::from_str::<Value>(&b).unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!((s, msg), want(text), "{body}");
    }
    let (s, b, _) = post(
        &gw,
        "/v1/tasks/bad id/progress",
        Some(&gw.svc_token),
        r#"{"note":"x"}"#,
    )
    .await;
    assert_eq!(s, 400, "{b}");
    assert_eq!(
        serde_json::from_str::<Value>(&b).unwrap()["error"]["message"],
        "invalid_request_error: external_id is malformed"
    );
    // Positive control: nothing was written by any of the refusals, and a good body is accepted.
    assert_eq!(
        progress(&gw, &gw.svc_token, "t-1", &json!({"note": "ok"}))
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn progress_body_over_4_kib_is_413_and_a_4_kib_body_is_not() {
    let gw = world(None).await;
    new_task(&gw, "echo", "t-1").await;
    let pad = |total: usize| {
        let base = r#"{"note":"ok"}"#;
        format!("{base}{}", " ".repeat(total - base.len()))
    };
    let (s, b, _) = post(&gw, &progress_path("t-1"), Some(&gw.svc_token), &pad(4096)).await;
    assert_eq!(s, 200, "exactly 4096 bytes is accepted (G21): {b}");
    let (s, b, _) = post(&gw, &progress_path("t-1"), Some(&gw.svc_token), &pad(4097)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (413, "request_too_large"));
}

#[tokio::test]
async fn progress_a_missing_or_bad_token_is_401_before_the_body_is_read() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world(None).await;
    new_task(&gw, "echo", "legit").await;
    for token in [None, Some("garbage")] {
        let mut c = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
        let auth = token
            .map(|t| format!("x-kubeclaw-delegation: {t}\r\n"))
            .unwrap_or_default();
        let head = format!(
            "POST /v1/tasks/legit/progress HTTP/1.1\r\nhost: x\r\n{auth}content-type: application/json\r\ncontent-length: 4000\r\n\r\n{{\"no"
        );
        c.write_all(head.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 12];
        tokio::time::timeout(HANG, c.read_exact(&mut buf))
            .await
            .expect("answered without the body")
            .unwrap();
        assert_eq!(&buf[..], b"HTTP/1.1 401");
        // The rest of the answer carries the spec's exact text for the case.
        let mut rest = Vec::new();
        for _ in 0..8 {
            let mut chunk = [0u8; 2048];
            match tokio::time::timeout(Duration::from_secs(2), c.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => rest.extend_from_slice(&chunk[..n]),
                _ => break,
            }
            if String::from_utf8_lossy(&rest).contains("}}") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&rest);
        let want = match token {
            None => "no_token: a delegation token is required (x-api-key or x-kubeclaw-delegation)",
            Some(_) => "invalid_token: the delegation token was not accepted",
        };
        assert!(text.contains(want), "{token:?}: {text}");
    }
}

#[tokio::test]
async fn progress_with_a_turn_token_is_wrong_kind_without_uses_tasks_is_not_declared_and_for_a_disabled_principal_is_refused(
) {
    let gw = world(None).await;
    new_task(&gw, "echo", "t-1").await;
    let body = json!({"note": "x"});
    let turn = gw
        .ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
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
    let (s, b, _) = progress(&gw, &turn, "t-1", &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = progress(&gw, &gw.svc_token, "t-1", &body).await;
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
    let (s, b, _) = progress(&gw, &gw.svc_token, "t-1", &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    // Positive control: re-declared and re-enabled, the same call succeeds.
    assert_eq!(progress(&gw, &gw.svc_token, "t-1", &body).await.0, 200);
}

#[tokio::test]
async fn progress_on_an_unknown_foreign_or_job_id_is_the_same_empty_404_and_one_probe_row_a_minute()
{
    let gw = world(None).await;
    insert_capability(&gw.pool, "other", json!({"tasks": true})).await;
    let other_svc = insert_user(&gw.pool, "svc:other", "service").await;
    let other = gw
        .ring
        .mint_delegation(
            &svc_claims(other_svc, "other", 0),
            Duration::from_secs(3600),
        )
        .unwrap();
    let id = new_task(&gw, "echo", "echo-task").await;
    // A job row whose external id the capability tries to address.
    // A REAL `source = 'job'` row under the SAME capability name as the caller: only the source predicate can refuse it.
    let job_id = uuid::Uuid::new_v4();
    let job_ext = task::job_external_id(job_id);
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    let created = task::create_task(
        &gw.pool,
        &task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(job_id),
            global_cap: Some(100),
            capability: "echo",
            external_id: &job_ext,
            principal: PrincipalId(gw.user),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "background tool echo",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(created, task::CreateOutcome::Created(_)),
        "the job row exists: {created:?}"
    );
    let body = json!({"note": "x"});
    for (token, ext) in [
        (&other, "echo-task"),
        (&gw.svc_token, "never-existed"),
        (&gw.svc_token, job_ext.as_str()),
    ] {
        let (s, b, _) = progress(&gw, token, ext, &body).await;
        assert_eq!((s, b.as_str()), (404, ""), "{ext}");
    }
    let probes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource IN ('task-probe:echo', 'task-probe:other') AND verdict = 'deny'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(
        probes, 2,
        "exactly one probe row per capability per minute (echo and other), got {probes}"
    );
    let foreign: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("task:{}", id.0))
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        foreign, 0,
        "no task:<id> row is ever written for the foreign id"
    );
    assert!(
        row(&gw, id).await.progress_note.is_none(),
        "the foreign write changed nothing"
    );
    // Positive control: the owner's update lands.
    assert_eq!(
        progress(&gw, &gw.svc_token, "echo-task", &body).await.0,
        200
    );
}

#[tokio::test]
async fn progress_on_a_finished_task_is_409_task_not_running() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "t-1").await;
    assert_eq!(
        complete(&gw, &gw.svc_token, "t-1", &ok_body("done"))
            .await
            .0,
        202
    );
    let (s, b, _) = progress(&gw, &gw.svc_token, "t-1", &json!({"note": "late"})).await;
    assert_eq!((s, gateway_code(&b).as_str()), (409, "task_not_running"));
    assert!(
        row(&gw, id).await.progress_note.is_none(),
        "the note is not written"
    );
}

#[tokio::test]
async fn progress_twice_in_ten_seconds_is_429_with_retry_after_and_the_second_note_is_not_stored() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "t-1").await;
    assert_eq!(
        progress(&gw, &gw.svc_token, "t-1", &json!({"note": "first"}))
            .await
            .0,
        200
    );
    let (s, b, h) = progress(&gw, &gw.svc_token, "t-1", &json!({"note": "second"})).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (429, "task_progress_rate_limited")
    );
    let retry: u64 = h
        .get("retry-after")
        .expect("Retry-After header")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=10).contains(&retry), "{retry}");
    assert_eq!(row(&gw, id).await.progress_note.as_deref(), Some("first"));
    // Positive control: after the interval the next update wins (latest wins).
    age_progress(&gw, id).await;
    assert_eq!(
        progress(&gw, &gw.svc_token, "t-1", &json!({"note": "third"}))
            .await
            .0,
        200
    );
    assert_eq!(row(&gw, id).await.progress_note.as_deref(), Some("third"));
}

#[tokio::test]
async fn a_successful_progress_update_writes_no_authz_audit_row() {
    let gw = world(None).await;
    new_task(&gw, "echo", "t-1").await;
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit")
            .fetch_one(&gw.pool)
            .await
            .unwrap()
    };
    let before = count().await;
    assert_eq!(
        progress(&gw, &gw.svc_token, "t-1", &json!({"note": "x"}))
            .await
            .0,
        200
    );
    assert_eq!(count().await, before);
}

#[tokio::test]
async fn progress_does_not_take_a_completion_permit() {
    // Zero completion permits: a completion could never run, a progress update must still answer.
    let gw = world(Some(0)).await;
    new_task(&gw, "echo", "t-1").await;
    assert_eq!(
        progress(&gw, &gw.svc_token, "t-1", &json!({"note": "x"}))
            .await
            .0,
        200
    );
    assert_eq!(
        complete(&gw, &gw.svc_token, "t-1", &ok_body("x")).await.0,
        429,
        "control: a completion is refused with no permit"
    );
}

#[tokio::test]
async fn router_405_on_get_to_progress() {
    let gw = world(None).await;
    let resp = reqwest::Client::new()
        .get(format!("http://{}{}", gw.addr, progress_path("t-1")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(
        v["error"]["message"],
        "method_not_allowed: unsupported method"
    );
}

// ---- C9: gateway review fixes (G1 per-caller completion cap, G2 disabled user, G3 own service token only) ----

/// Holds a completion open: the head and the first bytes of `body` are sent, the rest is withheld. The caller keeps the stream.
async fn stalled_completion(gw: &Gw, token: &str, ext: &str, body: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut s = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    let head = format!(
        "POST /v1/tasks/{ext}/complete HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {token}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(&body.as_bytes()[..5]).await.unwrap();
    s
}

async fn wait_available(gw: &Gw, n: usize) {
    tokio::time::timeout(HANG, async {
        while gw.state.completion_permits_available() != n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the server never reached the expected number of free completion permits");
}

async fn second_capability(gw: &Gw, name: &str) -> (Uuid, String) {
    let svc = insert_user(&gw.pool, &format!("svc:{name}"), "service").await;
    insert_capability(&gw.pool, name, json!({"tasks": true})).await;
    let tok = gw.ring.mint_delegation(&svc_claims(svc, name, 0), Duration::from_secs(3600)).unwrap();
    (svc, tok)
}

#[tokio::test]
async fn a_caller_cannot_hold_more_than_two_completion_permits() {
    let gw = world(None).await;
    let (_, other_tok) = second_capability(&gw, "other").await;
    for ext in ["a", "b", "c"] {
        new_task(&gw, "echo", ext).await;
    }
    new_task(&gw, "other", "o").await;
    let body = ok_body("x").to_string();
    let _a = stalled_completion(&gw, &gw.svc_token, "a", &body).await;
    let _b = stalled_completion(&gw, &gw.svc_token, "b", &body).await;
    wait_available(&gw, 2).await;
    let (s, b, h) = post(&gw, "/v1/tasks/c/complete", Some(&gw.svc_token), &body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (429, "concurrency_cap"), "{b}");
    assert_eq!(h["retry-after"], "1");
    assert_eq!(gw.state.completion_permits_available(), 2, "the refused third took no global permit");
    // Another capability is unaffected although the global pool is half used.
    assert_eq!(complete(&gw, &other_tok, "o", &ok_body("y")).await.0, 202);
}

#[tokio::test]
async fn a_completion_for_an_unknown_task_takes_no_permit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = world(None).await;
    let before = gw.state.completion_permits_available();
    let mut held = Vec::new();
    for _ in 0..6 {
        let mut c = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
        let head = format!(
            "POST /v1/tasks/ghost/complete HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {}\r\ncontent-type: application/json\r\ncontent-length: 1000000\r\n\r\n{{\"cont",
            gw.svc_token
        );
        c.write_all(head.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 12];
        tokio::time::timeout(HANG, c.read_exact(&mut buf)).await.expect("answered without the body").unwrap();
        assert_eq!(&buf[..], b"HTTP/1.1 404");
        assert_eq!(gw.state.completion_permits_available(), before);
        held.push(c);
    }
    new_task(&gw, "echo", "real").await;
    assert_eq!(complete(&gw, &gw.svc_token, "real", &ok_body("fine")).await.0, 202);
}

fn task_token(gw: &Gw, id: TaskId, epoch: i32) -> String {
    gw.ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: Some(epoch),
                task_id: Some(id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(300),
        )
        .unwrap()
}

#[tokio::test]
async fn a_disabled_user_is_refused_with_a_capability_task_token() {
    let upstream = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":1,"output_tokens":1}}"#,
            "application/json",
        ))
        .mount(&upstream)
        .await;
    let gw = world_with(None, &upstream.uri()).await;
    let id = new_task(&gw, "echo", "dis").await;
    let token = task_token(&gw, id, 0);
    let llm = || async {
        let r = reqwest::Client::new()
            .post(format!("http://{}/v1/messages", gw.addr))
            .header("x-api-key", &token)
            .json(&json!({"model": "m", "max_tokens": 5, "messages": []}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    assert_eq!(llm().await.0, 200, "positive control");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(gw.user).execute(&gw.pool).await.unwrap();
    let (s, b) = llm().await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "principal_disabled"), "{b}");
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'deny' AND reason = 'principal_disabled'")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert!(denied >= 1, "audited");
}

#[tokio::test]
async fn task_routes_refuse_a_child_service_token_of_another_capability() {
    let gw = world(None).await;
    let (_, _other_tok) = second_capability(&gw, "other").await;
    new_task(&gw, "other", "o-1").await;
    // `mint_child`'s shape: the CALLER's sub and epoch (svc:echo), `via` = the callee.
    for depth in [1u8, 2] {
        let mut c = svc_claims(gw.svc, "other", 0);
        c.depth = depth;
        let tok = gw.ring.mint_delegation(&c, Duration::from_secs(300)).unwrap();
        for path in ["/v1/tasks/o-1/complete", "/v1/tasks/o-1/delegation", "/v1/tasks/o-1/progress"] {
            let (s, b, _) = post(&gw, path, Some(&tok), &ok_body("x").to_string()).await;
            assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"), "depth {depth} {path}: {b}");
        }
    }
    assert_eq!(row(&gw, task::find_by_external_id(&gw.pool, "capability", "other", "o-1").await.unwrap().unwrap().id).await.status, TaskStatus::Running);
}

#[tokio::test]
async fn task_routes_refuse_a_depth_two_token() {
    let gw = world(None).await;
    new_task(&gw, "echo", "d2").await;
    let mut c = svc_claims(gw.svc, "echo", 0);
    c.depth = 2;
    let tok = gw.ring.mint_delegation(&c, Duration::from_secs(300)).unwrap();
    let (s, b, _) = post(&gw, "/v1/tasks/d2/complete", Some(&tok), &ok_body("x").to_string()).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"), "{b}");
    assert_eq!(complete(&gw, &gw.svc_token, "d2", &ok_body("x")).await.0, 202, "positive control: depth 1");
}

#[tokio::test]
async fn the_task_delegation_epoch_comes_from_the_capabilitys_service_principal() {
    let gw = world(None).await;
    new_task(&gw, "echo", "ep").await;
    sqlx::query(r#"UPDATE "user" SET token_epoch = 1 WHERE id = $1"#).bind(gw.svc).execute(&gw.pool).await.unwrap();
    // A service token minted with a HIGHER claimed epoch than the principal's (admission only requires claim >= current).
    let high = gw.ring.mint_delegation(&svc_claims(gw.svc, "echo", 7), Duration::from_secs(300)).unwrap();
    let (s, b, _) = post(&gw, "/v1/tasks/ep/delegation", Some(&high), "").await;
    assert_eq!(s, 200, "{b}");
    let claims = gw.ring.verify_delegation(serde_json::from_str::<Value>(&b).unwrap()["delegation"].as_str().unwrap()).unwrap();
    assert_eq!(claims.epoch, Some(1), "the principal's current epoch, not the caller's claim");
    // Rotating svc:echo refuses the delegation minted before the rotation.
    sqlx::query(r#"UPDATE "user" SET token_epoch = 2 WHERE id = $1"#).bind(gw.svc).execute(&gw.pool).await.unwrap();
    let r = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", serde_json::from_str::<Value>(&b).unwrap()["delegation"].as_str().unwrap())
        .json(&json!({"model": "m", "max_tokens": 5, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
}

#[tokio::test]
async fn an_all_guard_hook_delegation_still_completes_its_own_task() {
    let gw = world(None).await;
    new_task(&gw, "echo", "hook").await;
    // `service_delegation`: depth 1, `sub = svc:<guard>`, `via = capability:<guard>`, carrying a hop count.
    let mut c = svc_claims(gw.svc, "echo", 0);
    c.guard_hops = Some(1);
    let tok = gw.ring.mint_delegation(&c, Duration::from_secs(300)).unwrap();
    assert_eq!(complete(&gw, &tok, "hook", &ok_body("done")).await.0, 202);
}

/// C9-1 moved authority and the task-row read ahead of the completion permit and the body read, so malformed bodies are answered 400 by a
/// gateway that has a database (the id checks of `untrusted_input_is_validated_before_any_database_access` still run before any query).
#[tokio::test]
async fn completion_body_validation_runs_after_authority_and_before_the_write() {
    let gw = world(None).await;
    let id = new_task(&gw, "echo", "ok-id").await;
    for (what, body) in [
        ("duplicate keys", r#"{"content":[],"content":[]}"#),
        ("isError not a boolean", r#"{"content":[],"isError":"no"}"#),
        ("content not an array", r#"{"content":{}}"#),
        ("not json", "{"),
    ] {
        let (s, b, _) = post(&gw, "/v1/tasks/ok-id/complete", Some(&gw.svc_token), body).await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (400, "invalid_request_error"),
            "{what}: {b}"
        );
    }
    assert_eq!(row(&gw, id).await.status, TaskStatus::Running, "nothing was stored");
}

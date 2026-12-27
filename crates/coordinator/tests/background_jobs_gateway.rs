//! G5c admission for JOB tasks (docs/specs/2026-10-07-v2-background-tool-jobs.md §12): the real gateway router over
//! a real Postgres, driven over HTTP with task-mode delegations whose `via` is `tool:<name>`.
mod common;
use common::gateway_code;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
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
    _g: kubeclaw_test_support::Guard,
}

/// `slow` is a registry tool declaring `background` and `uses {llm, capabilities: [y]}`; `y` is a capability;
/// `u` (human) holds `llm:messages` and `capability:y` on channel `chan`; conversation `conv`. NO `svc:slow` exists.
async fn world(nested_per_task: Option<&'static str>, upstream: &str) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let cfg = GatewayConfig::from_lookup(|k| {
        (k == "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK")
            .then(|| nested_per_task.map(str::to_string))
            .flatten()
    })
    .unwrap()
    .with_default_model("m");
    let state = Arc::new(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            cfg,
            upstream,
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::insert_channel(&pool, "chan").await;
    let user: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('u', 'human', 'active') RETURNING id"#)
        .fetch_one(&pool).await.unwrap();
    common::insert_background_tool(
        &pool,
        "slow",
        3600,
        json!({"llm": true, "capabilities": ["y"]}),
    )
    .await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('y', $1, 'http://y:8080/mcp', '{}', '{}', '{}'::jsonb)")
        .bind(format!("registry.example/y@sha256:{}", "0".repeat(64))).execute(&pool).await.unwrap();
    for res in ["llm:messages", "capability:y"] {
        common::grant_role(&pool, "user", &user.to_string(), "invoke", res).await;
        common::grant_role(&pool, "channel_instance", "chan", "invoke", res).await;
    }
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    Gw {
        addr,
        pool,
        ring,
        user,
        _g: g,
    }
}

async fn new_job(gw: &Gw, tool: &str) -> TaskId {
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let ext = task::job_external_id(id);
    match task::create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: tool,
            external_id: &ext,
            principal: PrincipalId(gw.user),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "t",
            description: "background tool slow",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

fn job_token(gw: &Gw, tool: &str, id: TaskId, via: Option<&str>) -> String {
    gw.ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: via
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("tool:{tool}")),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap()
}

async fn messages(gw: &Gw, token: &str) -> (u16, String) {
    let r = tokio::time::timeout(
        HANG,
        reqwest::Client::new()
            .post(format!("http://{}/v1/messages", gw.addr))
            .header("x-api-key", token)
            .json(&json!({"model": "m", "max_tokens": 5, "messages": []}))
            .send(),
    )
    .await
    .expect("no hang")
    .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn mock_upstream_ok() -> wiremock::MockServer {
    let s = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/anthropic/v1/messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "application/json",
        ))
        .mount(&s)
        .await;
    s
}

#[tokio::test]
async fn a_job_delegation_is_admitted_while_the_task_runs_and_charges_the_original_principal_not_a_service_principal(
) {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:slow', 'service', 'active') RETURNING id"#)
        .fetch_one(&gw.pool).await.unwrap();
    for (p, ch) in [
        (Some(gw.user), None),
        (Some(svc), None),
        (None, Some("chan")),
    ] {
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 'llm_call', 5, 5, 0)")
            .bind(p).bind(ch).execute(&gw.pool).await.unwrap();
    }
    let id = new_job(&gw, "slow").await;
    let tok = job_token(&gw, "slow", id, None);
    let (s, b) = messages(&gw, &tok).await;
    assert_eq!(s, 200, "{b}");
    let bucket = |p: Option<Uuid>, ch: Option<&'static str>| {
        let pool = gw.pool.clone();
        async move {
            sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal IS NOT DISTINCT FROM $1::uuid AND channel_instance_id IS NOT DISTINCT FROM $2::text AND kind = 'llm_call'")
                .bind(p).bind(ch).fetch_one(&pool).await.unwrap()
        }
    };
    assert!(
        (bucket(Some(gw.user), None).await - 4.0).abs() < 1e-9,
        "the ORIGINAL principal paid"
    );
    assert!(
        (bucket(None, Some("chan")).await - 4.0).abs() < 1e-9,
        "the channel paid"
    );
    assert!(
        (bucket(Some(svc), None).await - 5.0).abs() < 1e-9,
        "the same-named service principal was never charged"
    );
    assert_eq!(
        task::get_task(&gw.pool, id)
            .await
            .unwrap()
            .unwrap()
            .nested_calls,
        1
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND via = 'tool:slow' AND verdict = 'allow' AND reason LIKE 'task-mode call to llm:messages%'")
        .bind(format!("task:{}", id.0)).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(rows, 1, "R9: audited under the task resource, via the TOOL");
    assert_eq!(up.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_row_is_the_authority_every_ending_is_task_ended_whatever_the_token_exp() {
    let up = mock_upstream_ok().await;
    // Each ending path gets a fresh world (the deletion cases are destructive); the control (still running) is
    // admitted first in every one.
    for what in ["cancel", "timeout", "tool_removed", "conversation_deleted"] {
        let gw = world(None, &up.uri()).await;
        let id = new_job(&gw, "slow").await;
        let tok = job_token(&gw, "slow", id, None);
        assert_eq!(messages(&gw, &tok).await.0, 200, "{what}: control");
        match what {
            "cancel" => {
                task::admin_cancel_task(&gw.pool, id, PrincipalId(gw.user))
                    .await
                    .unwrap();
            }
            "timeout" => {
                sqlx::query(
                    "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1",
                )
                .bind(id.0)
                .execute(&gw.pool)
                .await
                .unwrap();
                task::timeout_overdue(&gw.pool, 10).await.unwrap();
            }
            "tool_removed" => {
                sqlx::query("DELETE FROM tool_manifest WHERE name = 'slow'")
                    .execute(&gw.pool)
                    .await
                    .unwrap();
                assert_eq!(task::cancel_removed_tools(&gw.pool, 10).await.unwrap(), 1);
            }
            _ => {
                sqlx::query("DELETE FROM conversation WHERE channel_instance_id = 'chan'")
                    .execute(&gw.pool)
                    .await
                    .unwrap();
            }
        }
        let (s, b) = messages(&gw, &tok).await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (401, "task_ended"),
            "{what}: {b}"
        );
    }
}

#[tokio::test]
async fn a_deleted_manifest_under_a_running_row_is_via_unknown_and_a_narrowed_uses_is_not_declared_then_admitted_again_when_restored(
) {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    let tok = job_token(&gw, "slow", id, None);
    assert_eq!(messages(&gw, &tok).await.0, 200, "control");
    // Narrow uses.llm: refused not_declared (the LIVE manifest is re-read on EVERY request) ...
    sqlx::query(
        "UPDATE tool_manifest SET uses = '{\"capabilities\":[\"y\"]}'::jsonb WHERE name = 'slow'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    let (s, b) = messages(&gw, &tok).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"), "{b}");
    // ... and admitted again when restored (the row never changed).
    sqlx::query("UPDATE tool_manifest SET uses = '{\"llm\":true,\"capabilities\":[\"y\"]}'::jsonb WHERE name = 'slow'").execute(&gw.pool).await.unwrap();
    assert_eq!(messages(&gw, &tok).await.0, 200);
    // Manifest gone but the row still running (the sweeper has not run): via_unknown.
    sqlx::query("DELETE FROM tool_manifest WHERE name = 'slow'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = messages(&gw, &tok).await;
    assert_eq!(gateway_code(&b), "via_unknown", "{s} {b}");
    assert_eq!(
        task::get_task(&gw.pool, id).await.unwrap().unwrap().status,
        task::TaskStatus::Running
    );
}

#[tokio::test]
async fn consistency_and_principal_refusals() {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    // A capability-shaped via at depth 1 is not the job's: invalid_token (Reason::BadToken).
    let (s, b) = messages(&gw, &job_token(&gw, "slow", id, Some("capability:slow"))).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (401, "invalid_token"),
        "{b}"
    );
    // Another tool's name: invalid_token as well.
    let (_, b) = messages(&gw, &job_token(&gw, "slow", id, Some("tool:other"))).await;
    assert_eq!(gateway_code(&b), "invalid_token");
    // A disabled principal: principal_disabled.
    assert_eq!(
        messages(&gw, &job_token(&gw, "slow", id, None)).await.0,
        200,
        "control"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (_, b) = messages(&gw, &job_token(&gw, "slow", id, None)).await;
    assert_eq!(gateway_code(&b), "principal_disabled", "{b}");
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND via = 'tool:slow' AND verdict = 'deny' AND reason LIKE 'principal_disabled%'")
        .bind(gw.user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denied, 1, "the refusal is audited, via the TOOL");
}

/// R11: the pending twin of the disabled refusal above. A job delegation whose ORIGINAL principal is `pending` is
/// refused `principal_disabled` (the task-mode check is the positive `principal_is_active`), and the refusal is audited.
#[tokio::test]
async fn a_pending_original_principal_is_refused_a_job_delegation() {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    assert_eq!(
        messages(&gw, &job_token(&gw, "slow", id, None)).await.0,
        200,
        "control: active principal admitted"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b) = messages(&gw, &job_token(&gw, "slow", id, None)).await;
    assert_eq!(s, 403, "{b}");
    assert_eq!(gateway_code(&b), "principal_disabled", "{b}");
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND via = 'tool:slow' AND verdict = 'deny' AND reason LIKE 'principal_disabled%'")
        .bind(gw.user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denied, 1, "the refusal is audited, via the TOOL");
}

#[tokio::test]
async fn a_same_named_capability_neither_admits_nor_refuses_a_job_task_token() {
    // Round-3 (e): admission for source='job' NEVER consults svc:<name>.
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    // (a) NO svc:slow at all: admitted (world() created none).
    let id = new_job(&gw, "slow").await;
    assert_eq!(
        messages(&gw, &job_token(&gw, "slow", id, None)).await.0,
        200,
        "no service principal needed"
    );
    // (b) a DISABLED svc:slow and a capability `slow`: still admitted.
    sqlx::query(
        r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:slow', 'service', 'disabled')"#,
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('slow', $1, 'http://slow:8080/mcp', '{}', '{}', '{\"tasks\":true,\"llm\":true}'::jsonb)")
        .bind(format!("registry.example/slow@sha256:{}", "0".repeat(64))).execute(&gw.pool).await.unwrap();
    assert_eq!(
        messages(&gw, &job_token(&gw, "slow", id, None)).await.0,
        200,
        "a disabled same-named service principal does not refuse a job"
    );
    // (c) POSITIVE CONTROL: the capability-row twin IS refused principal_disabled by that same disabled svc:slow.
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    let CreateOutcome::Created(cap_row) = task::create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "slow",
            external_id: "cap-1",
            principal: PrincipalId(gw.user),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "t",
            description: "d",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap() else {
        panic!()
    };
    let cap_tok = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "capability:slow".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(cap_row.id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let (_, b) = messages(&gw, &cap_tok).await;
    assert_eq!(gateway_code(&b), "principal_disabled", "{b}");
}

#[tokio::test]
async fn the_per_task_budget_is_shared_with_job_delegations() {
    let up = mock_upstream_ok().await;
    let gw = world(Some("2"), &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    let tok = job_token(&gw, "slow", id, None);
    assert_eq!(messages(&gw, &tok).await.0, 200);
    assert_eq!(messages(&gw, &tok).await.0, 200);
    let (s, b) = messages(&gw, &tok).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (429, "task_budget_exceeded"),
        "{b}"
    );
}

#[tokio::test]
async fn a_job_delegation_cannot_complete_or_mint_anything_and_the_row_is_left_byte_identical() {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    let ext = task::job_external_id(id.0);
    let snapshot = |pool: PgPool| async move {
        sqlx::query_as::<_, (String, Option<String>, String, i32, Option<Value>)>(
            "SELECT status, cancelled_by, delivery_status, nested_calls, result_content FROM task WHERE id = $1")
            .bind(id.0).fetch_one(&pool).await.unwrap()
    };
    let before = snapshot(gw.pool.clone()).await;
    let tok = job_token(&gw, "slow", id, None);
    let post = |path: String, token: String| {
        let addr = gw.addr;
        async move {
            let r = reqwest::Client::new()
                .post(format!("http://{addr}{path}"))
                .header("x-kubeclaw-delegation", token)
                .header("content-type", "application/json")
                .body(r#"{"content":[{"type":"text","text":"forged"}],"isError":false}"#)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    // (i) the job-source task delegation on both task routes: refused wrong_kind (service mode required).
    for path in [
        format!("/v1/tasks/{ext}/complete"),
        format!("/v1/tasks/{}/delegation", id.0),
        format!("/v1/tasks/{ext}/delegation"),
    ] {
        let (s, b) = post(path.clone(), tok.clone()).await;
        assert_eq!(gateway_code(&b), "wrong_kind", "{path}: {s} {b}");
    }
    assert_eq!(snapshot(gw.pool.clone()).await, before, "no row changed");
    // (ii) a SERVICE token of a capability named like the tool gets the empty 404 for the job key (key space).
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:slow', 'service', 'active') RETURNING id"#)
        .fetch_one(&gw.pool).await.unwrap();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('slow', $1, 'http://slow:8080/mcp', '{}', '{}', '{\"tasks\":true}'::jsonb)")
        .bind(format!("registry.example/slow@sha256:{}", "0".repeat(64))).execute(&gw.pool).await.unwrap();
    let svc_tok = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: svc.to_string(),
                via: "capability:slow".into(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(0),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let (s, b) = post(format!("/v1/tasks/{ext}/complete"), svc_tok.clone()).await;
    assert_eq!(
        (s, b.as_str()),
        (404, ""),
        "the job key is invisible to the capability source"
    );
    assert_eq!(snapshot(gw.pool.clone()).await, before);
    // Positive control: the same service token completes ITS OWN capability task.
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    task::create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "slow",
            external_id: "own-1",
            principal: PrincipalId(gw.user),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "t",
            description: "d",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    let (s, _) = post("/v1/tasks/own-1/complete".into(), svc_tok).await;
    assert_eq!(s, 202);
    // (iii) /mcp tools/call to a capability the TOOL does not declare is not_declared; one it declares is past admission.
    let mcp = |name: &'static str| {
        let (addr, tok) = (gw.addr, tok.clone());
        async move {
            let r = reqwest::Client::new().post(format!("http://{addr}/mcp")).header("x-kubeclaw-delegation", tok)
                .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":{}}})).send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let (_, b) = mcp("slow__x").await; // a REGISTERED capability (step ii) that the tool does not declare
    assert_eq!(gateway_code(&b), "not_declared", "{b}");
    let (_, b) = mcp("y__x").await; // y is declared: admission passes (the listing of http://y:8080 then fails upstream)
                                    // Admitted past the check phase; N1 step 9 resolves the tool against the callee's listing first, and
                                    // http://y:8080 is unreachable: a fixed isError result, before any dial of the call itself.
    assert!(
        b.contains(r#""isError":true"#) && b.contains("could not verify the tool definition"),
        "{b}"
    );
    let allowed: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:y' AND via = 'tool:slow' AND verdict = 'allow'")
        .fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        allowed, 1,
        "the declared callee was authorized, via the TOOL"
    );
}

#[tokio::test]
async fn the_channel_ceiling_and_the_channel_claim_bind_a_job_delegation() {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    let tok = job_token(&gw, "slow", id, None);
    assert_eq!(messages(&gw, &tok).await.0, 200, "control");
    // A channel claim that is not the row's channel: invalid_token (the claims disagree with the row).
    let wrong = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "tool:slow".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("other-chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let (s, b) = messages(&gw, &wrong).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (401, "invalid_token"),
        "{b}"
    );
    // Withdraw ONLY the channel's grants (the user keeps them): the channel ceiling refuses.
    sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = 'chan'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    let (s, b) = messages(&gw, &tok).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (403, "not_permitted"),
        "{b}"
    );
}

#[tokio::test]
async fn a_depth_two_child_on_a_job_row_follows_the_callees_uses_and_stays_bound_to_the_task() {
    let up = mock_upstream_ok().await;
    let gw = world(None, &up.uri()).await;
    let id = new_job(&gw, "slow").await;
    let child = |depth: u8| {
        gw.ring
            .mint_delegation(
                &DelegationClaims {
                    tree: None,
                    cid: None,
                    agent_run: None,
                    guard_hops: None,
                    sub: gw.user.to_string(),
                    via: "capability:y".into(), // the CALLEE's via, as `mint_child` carries it
                    mode: DelegationMode::Task,
                    turn_id: None,
                    channel_instance: Some("chan".into()),
                    conversation_ref: Some("conv".into()),
                    depth,
                    epoch: Some(0),
                    task_id: Some(id.0.to_string()),
                    scope: kubeclaw_broker::ScopeClaim::Unscoped,
                },
                Duration::from_secs(3600),
            )
            .unwrap()
    };
    // y declares no llm: refused not_declared (the callee's own uses decide, not the tool's).
    let (s, b) = messages(&gw, &child(2)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"), "{b}");
    // Once y declares llm it is admitted (positive control), charged to the original principal.
    sqlx::query("UPDATE capability_manifest SET uses = '{\"llm\":true}'::jsonb WHERE name = 'y'")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(messages(&gw, &child(2)).await.0, 200);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND via = 'capability:y' AND verdict = 'allow'")
        .bind(format!("task:{}", id.0)).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(rows, 1);
    // The child is still bound to the task row: cancelled => task_ended.
    task::admin_cancel_task(&gw.pool, id, PrincipalId(gw.user))
        .await
        .unwrap();
    let (s, b) = messages(&gw, &child(2)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (401, "task_ended"), "{b}");
}

#[tokio::test]
async fn a_job_task_uses_the_deployment_value() {
    // A capability manifest of the same name as the tool, with a member of 1, must not narrow a job task.
    let up = mock_upstream_ok().await;
    let gw = world(Some("2"), &up.uri()).await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('slow', $1, 'http://slow:8080/mcp', '{}', '{}', '{\"nested_calls_per_task\": 1}'::jsonb)")
        .bind(format!("registry.example/slow@sha256:{}", "0".repeat(64)))
        .execute(&gw.pool)
        .await
        .unwrap();
    let id = new_job(&gw, "slow").await;
    let tok = job_token(&gw, "slow", id, None);
    assert_eq!(messages(&gw, &tok).await.0, 200);
    assert_eq!(
        messages(&gw, &tok).await.0,
        200,
        "the second call passes: the member does not apply to a job"
    );
    assert_eq!(
        messages(&gw, &tok).await.0,
        429,
        "the deployment value of 2 applies"
    );
}

//! The `kubeclaw.on_task_complete` worker against an in-process MCP server (wiremock) and a real database
//! (docs/specs/2026-10-28-v2-task-complete-hook.md sections 4.4, 4.5, 6.2). One test per row of the decision table.
mod common;

use chrono::{DateTime, Utc};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::lifecycle::PassReport;
use kubeclaw_coordinator::task::events::{deliver_pass, spawn_task_event_worker, TaskEventDeps};
use kubeclaw_coordinator::HttpMcpClient;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    insert_channel as insert_channel_with, widen_unverified_ceiling,
};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wiremock::matchers::body_partial_json;

const HOOK: &str = "kubeclaw.on_task_complete";

/// Answers with `body` carrying the REQUEST'S OWN id (the client rejects a canned id).
struct EchoId(serde_json::Value);
impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let mut body = self.0.clone();
        body["id"] = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200).set_body_json(body)
    }
}

fn reply(result: serde_json::Value) -> EchoId {
    EchoId(json!({"jsonrpc": "2.0", "id": 2, "result": result}))
}
fn ok_reply() -> EchoId {
    reply(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}))
}

/// `inner`'s answer after `delay` (a hung notifier).
struct Delayed(EchoId, Duration);
impl wiremock::Respond for Delayed {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        self.0.respond(req).set_delay(self.1)
    }
}

/// `initialize` and `notifications/initialized` always succeed; `tools/call` is answered by `call`.
async fn mcp_server_with(call: impl wiremock::Respond + 'static) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "initialize"})))
        .respond_with(EchoId(json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}})))
        .mount(&server)
        .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(call)
        .mount(&server)
        .await;
    server
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    ring: Arc<KeyRing>,
    deps: TaskEventDeps,
    alice: PrincipalId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = Arc::new(KeyRing::generate("k1"));
    let deps = TaskEventDeps {
        pool: pool.clone(),
        client: Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        keyring: ring.clone(),
        policy: Arc::new(SqlPolicyEngine::new(pool.clone())),
        identity_token_max_bytes: 4096,
    };
    let alice = common::insert_user(&pool, "alice").await; // alice@example.com, active
    common::insert_channel(&pool, "chan").await; // oidc_jwt: a VERIFIED channel
    insert_channel_with(&pool, "chan-u", "none").await; // an unverified one
    World {
        pool,
        _g: g,
        ring,
        deps,
        alice,
    }
}

/// Registers `name` declaring `hooks`, with optional `identity_claims` and a raw `hook_config`.
async fn register(
    pool: &PgPool,
    name: &str,
    endpoint: &str,
    hooks: &[&str],
    claims: Option<serde_json::Value>,
    hook_config: serde_json::Value,
) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, identity_claims, hook_config) \
         VALUES ($1, $2, $3, '{}'::text[], $4, $5, $6)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(&hooks)
    .bind(claims)
    .bind(hook_config)
    .execute(pool)
    .await
    .unwrap();
}

/// `capability:notifier` for alice under `channel`'s ceiling (an unverified channel's ceiling is widened for it too).
async fn grant(w: &World, channel: &str) {
    common::grant_both(&w.pool, &w.alice, channel, "capability:notifier").await;
    if channel == "chan-u" {
        widen_unverified_ceiling(&w.pool, "capability:notifier").await;
    }
}

/// A capability task of alice's on `channel`, completed through the real `complete_task` (which writes the outbox rows).
async fn finished(w: &World, channel: &str, ext: &str, text: &str, is_error: bool) -> TaskId {
    let conv = load_or_create_conversation(&w.pool, channel, "conv-1")
        .await
        .unwrap();
    let id = match task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "scanner",
            external_id: ext,
            principal: w.alice,
            channel_instance: channel,
            conversation_ref: "conv-1",
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "scan example.org",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: Some("start_scan"),
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    };
    task::complete_task(
        &w.pool,
        "capability",
        "scanner",
        ext,
        &json!([{"type": "text", "text": text}]),
        is_error,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    id
}

/// Makes every pending row due again and clears any lease.
async fn make_due(pool: &PgPool) {
    sqlx::query("UPDATE task_event_outbox SET next_attempt_at = now() - interval '1 second', leased_until = NULL WHERE delivered_at IS NULL AND gave_up_at IS NULL")
        .execute(pool).await.unwrap();
}

async fn tool_calls(
    server: &wiremock::MockServer,
) -> Vec<(serde_json::Value, wiremock::http::HeaderMap)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| {
            let b = serde_json::from_slice::<serde_json::Value>(&r.body).ok()?;
            (b["method"] == "tools/call").then(|| (b, r.headers.clone()))
        })
        .collect()
}

/// The terminal audit rows the worker wrote (verb `admin`); the policy engine's own `invoke` rows are counted separately.
async fn admin_audits(pool: &PgPool) -> Vec<(String, String, String, String, Option<String>)> {
    sqlx::query_as("SELECT verb, resource, verdict, reason, via FROM authz_audit WHERE verb = 'admin' AND via = 'task_event' ORDER BY id")
        .fetch_all(pool).await.unwrap()
}
async fn policy_rows(pool: &PgPool, verdict: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verb = 'invoke' AND resource = 'capability:notifier' AND verdict = $1")
        .bind(verdict).fetch_one(pool).await.unwrap()
}

type RowState = (
    i32,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<String>,
    DateTime<Utc>,
);
async fn row_state(pool: &PgPool) -> RowState {
    sqlx::query_as("SELECT attempts, last_error, delivered_at, gave_up_at, result_text, next_attempt_at FROM task_event_outbox ORDER BY id LIMIT 1")
        .fetch_one(pool).await.unwrap()
}

fn bearer(headers: &wiremock::http::HeaderMap) -> String {
    headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap()
        .to_string()
}

fn only(delivered: u32, retried: u32, gave_up: u32) -> PassReport {
    PassReport {
        delivered,
        retried,
        gave_up,
        ..Default::default()
    }
}

#[tokio::test]
async fn delivered_with_the_documented_payload_the_task_event_token_and_one_audit_row() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        Some(json!({"email": true, "username": true})),
        json!({}),
    )
    .await;
    grant(&w, "chan").await;
    let id = finished(&w, "chan", "ext-1", "scan found 3 issues", false).await;

    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 1);
    let (body, headers) = &calls[0];
    assert_eq!(body["params"]["name"], HOOK);
    let (event_id,): (Uuid,) = sqlx::query_as("SELECT event_id FROM task_event_outbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let args = &body["params"]["arguments"];
    assert_eq!(
        args.as_object().unwrap().len(),
        13,
        "exactly the thirteen documented keys (no result by default): {args}"
    );
    assert_eq!(args["event"], "task_completed");
    assert_eq!(args["event_id"], event_id.to_string());
    assert_eq!(args["task_id"], id.0.to_string());
    assert_eq!(args["principal"], w.alice.0.to_string());
    assert_eq!(
        (
            args["status"].as_str(),
            args["origin_capability"].as_str(),
            args["origin_tool"].as_str()
        ),
        (Some("completed"), Some("scanner"), Some("start_scan"))
    );
    assert_eq!(
        (
            args["channel_instance"].as_str(),
            args["description"].as_str()
        ),
        (Some("chan"), Some("scan example.org"))
    );
    assert!(args["progress_note"].is_null());
    assert!(args.get("conversation_ref").is_none() && !args.to_string().contains("conv-1"));
    assert!(
        args.get("result").is_none(),
        "no include_result: no result key"
    );
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, args).unwrap();
    assert_eq!(
        body["params"]["_meta"],
        json!({"progressToken": body["id"].clone()}),
        "only the progress token in _meta, no kubeclaw/* key"
    );
    assert!(
        headers.get("x-kubeclaw-delegation").is_none(),
        "no delegation"
    );
    assert!(headers.get("x-kubeclaw-user-credentials").is_none());

    let claims = w
        .ring
        .verifying_only()
        .verify_identity(&bearer(headers), "notifier")
        .unwrap();
    assert_eq!(claims.purpose.as_deref(), Some("task_event"));
    assert_eq!(
        (
            claims.principal.as_str(),
            claims.channel_instance.as_str(),
            claims.conversation_ref.as_str()
        ),
        (w.alice.0.to_string().as_str(), "chan", "")
    );
    assert_eq!(claims.channel_verified, Some(true));
    assert_eq!(claims.email, Some(Some("alice@example.com".to_string())));
    assert_eq!(claims.username.as_deref(), Some("alice"));
    assert!(claims.groups.is_none(), "only the declared claims");

    let a = admin_audits(&w.pool).await;
    assert_eq!(a.len(), 1, "exactly one terminal audit row: {a:?}");
    assert_eq!(
        (
            a[0].0.as_str(),
            a[0].1.as_str(),
            a[0].2.as_str(),
            a[0].4.as_deref()
        ),
        ("admin", "capability:notifier", "allow", Some("task_event"))
    );
    assert_eq!(a[0].3, format!("task_event:completed task={} event_id={event_id} outcome=delivered attempts=1 result_included=false", id.0));
    assert!(
        policy_rows(&w.pool, "allow").await >= 1,
        "positive control: the grant went through the PolicyEngine chokepoint"
    );
    let (attempts, err, delivered, gave_up, text, _) = row_state(&w.pool).await;
    assert_eq!((attempts, err, gave_up, text), (0, None, None, None));
    assert!(delivered.is_some());
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport::default(),
        "nothing left"
    );
    assert_eq!(tool_calls(&server).await.len(), 1);
}

#[tokio::test]
async fn a_principal_without_the_exact_grant_under_the_task_channels_ceiling_is_skipped_never_called(
) {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    let user = w.alice.0.to_string();
    // 1 no grant at all
    finished(&w, "chan", "n-1", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    // 2 the user holds it but the channel's ceiling does not
    common::grant_role(&w.pool, "user", &user, "invoke", "capability:notifier").await;
    finished(&w, "chan", "n-2", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    // 3 a per-tool grant on both sides does not satisfy the capability-level resource
    common::grant_both(&w.pool, &w.alice, "chan", "capability:notifier/start_scan").await;
    finished(&w, "chan", "n-3", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert!(
        tool_calls(&server).await.is_empty(),
        "no call was made for any of the three"
    );
    let rows: Vec<(Option<String>, i32)> =
        sqlx::query_as("SELECT last_error, attempts FROM task_event_outbox ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![(Some("not_authorized".to_string()), 0); 3]);
    let a = admin_audits(&w.pool).await;
    assert_eq!(a.len(), 3);
    assert!(
        a.iter().all(|r| r
            .3
            .contains("outcome=skipped:not_authorized attempts=0 result_included=false")),
        "{a:?}"
    );
    assert!(
        policy_rows(&w.pool, "deny").await >= 3,
        "the engine wrote its own deny rows"
    );
    // positive control: with the exact grant on both sides the very same capability is called
    common::grant_role(
        &w.pool,
        "channel_instance",
        "chan",
        "invoke",
        "capability:notifier",
    )
    .await;
    finished(&w, "chan", "n-4", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(tool_calls(&server).await.len(), 1);
}

#[tokio::test]
async fn a_disabled_principal_is_deferred_even_when_the_capability_declares_no_claims_and_delivered_after_reenable(
) {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await; // NO identity_claims: the mint alone would not refuse
    grant(&w, "chan").await;
    finished(&w, "chan", "d-1", "x", false).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    assert!(
        tool_calls(&server).await.is_empty(),
        "no token minted, no call made for a disabled user"
    );
    let (attempts, err, delivered, gave_up, _, next) = row_state(&w.pool).await;
    assert_eq!(
        (
            attempts,
            err.as_deref(),
            delivered.is_none(),
            gave_up.is_none()
        ),
        (1, Some("principal_not_active"), true, true)
    );
    let wait = (next - Utc::now()).num_milliseconds();
    assert!(
        (3_000..=5_500).contains(&wait),
        "first backoff is ~5 s out, got {wait} ms"
    );
    assert!(
        admin_audits(&w.pool).await.is_empty(),
        "a defer is not terminal: no audit row"
    );
    // re-enabled within the window: delivered on the next due pass
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport::default(),
        "not due yet"
    );
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(tool_calls(&server).await.len(), 1);
    assert!(admin_audits(&w.pool).await[0]
        .3
        .contains("outcome=delivered attempts=2"));
}

#[tokio::test]
async fn an_erase_deletes_the_pending_event_and_a_row_for_an_erased_user_gives_up() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    let admin = common::insert_user(&w.pool, "root").await;
    finished(&w, "chan", "e-1", "x", false).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.alice.0, admin, "admin")
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task_event_outbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "the erase deleted the undelivered event");
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), PassReport::default());
    // a row planted for the erased user (a worker that leased it before the erase committed): given up, nothing sent
    sqlx::query("INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) SELECT gen_random_uuid(), id, principal, 'notifier', 'completed', ended_at FROM task")
        .execute(&w.pool).await.unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("principal_erased")
    );
    assert!(tool_calls(&server).await.is_empty());
}

#[tokio::test]
async fn a_missing_channel_instance_gives_up_without_asking_the_policy_engine() {
    // Process-global counter, parallel tests: assert it rose by at least this row.
    let before = kubeclaw_coordinator::outbox_metrics::gave_up_total("task_event");
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "m-1", "x", false).await;
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("channel_missing")
    );
    assert!(
        kubeclaw_coordinator::outbox_metrics::gave_up_total("task_event") > before,
        "kubeclaw_outbox_gave_up_total{{outbox=task_event}} counts the give-up"
    );
    assert_eq!(
        policy_rows(&w.pool, "allow").await + policy_rows(&w.pool, "deny").await,
        0,
        "no authorize call against a ceiling that does not exist"
    );
    assert!(tool_calls(&server).await.is_empty());
}

#[tokio::test]
async fn an_unregistered_or_undeclared_capability_gives_up_and_the_spelling_is_resolved_at_delivery(
) {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    // spelling switched between enqueue and delivery: the call uses the CURRENT spelling
    finished(&w, "chan", "s-1", "x", false).await;
    sqlx::query("UPDATE capability_manifest SET hooks = ARRAY['kubeclaw/on_task_complete'] WHERE name = 'notifier'").execute(&w.pool).await.unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(
        tool_calls(&server).await[0].0["params"]["name"],
        "kubeclaw/on_task_complete"
    );
    // declared at enqueue, undeclared at delivery
    sqlx::query("UPDATE capability_manifest SET hooks = ARRAY['kubeclaw.on_task_complete']")
        .execute(&w.pool)
        .await
        .unwrap();
    finished(&w, "chan", "s-2", "x", false).await;
    sqlx::query("UPDATE capability_manifest SET hooks = '{}'::text[]")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    // removed before delivery
    sqlx::query("UPDATE capability_manifest SET hooks = ARRAY['kubeclaw.on_task_complete']")
        .execute(&w.pool)
        .await
        .unwrap();
    finished(&w, "chan", "s-3", "x", false).await;
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'notifier'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    let reasons: Vec<Option<String>> =
        sqlx::query_scalar("SELECT last_error FROM task_event_outbox ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        reasons,
        vec![
            None,
            Some("hook_not_declared".into()),
            Some("capability_unregistered".into())
        ]
    );
    assert_eq!(
        tool_calls(&server).await.len(),
        1,
        "only the first (positive control) was ever called"
    );
}

#[tokio::test]
async fn an_is_error_result_is_a_retry_and_the_body_never_reaches_the_row_or_the_audit() {
    let w = world().await;
    let server = mcp_server_with(reply(
        json!({"content": [{"type": "text", "text": "SECRET provider body"}], "isError": true}),
    ))
    .await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "f-1", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    let (attempts, err, ..) = row_state(&w.pool).await;
    assert_eq!((attempts, err.as_deref()), (1, Some("tool_error")));
    assert!(admin_audits(&w.pool).await.is_empty());
    let dump: String =
        sqlx::query_scalar("SELECT coalesce(string_agg(reason, ' '), '') FROM authz_audit")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(!dump.contains("SECRET"));
}

#[tokio::test]
async fn a_500_is_retried_with_the_first_backoff_and_audited_only_when_it_finally_succeeds() {
    let w = world().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "initialize"})))
        .respond_with(EchoId(json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}}))).mount(&server).await;
    wiremock::Mock::given(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    wiremock::Mock::given(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(ok_reply())
        .with_priority(5)
        .mount(&server)
        .await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "h-1", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    let (attempts, err, _, _, _, next) = row_state(&w.pool).await;
    assert_eq!((attempts, err.as_deref()), (1, Some("http_500")));
    assert!((3_000..=5_500).contains(&(next - Utc::now()).num_milliseconds()));
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport::default(),
        "not due yet"
    );
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert!(admin_audits(&w.pool).await[0]
        .3
        .contains("outcome=delivered attempts=2"));
}

#[tokio::test]
async fn a_hung_notifier_is_cut_at_budget_secs_and_retried_as_a_timeout() {
    let w = world().await;
    let server = mcp_server_with(Delayed(ok_reply(), Duration::from_secs(3))).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        None,
        json!({"kubeclaw.on_task_complete": {"budget_secs": 1}}),
    )
    .await;
    grant(&w, "chan").await;
    finished(&w, "chan", "t-1", "x", false).await;
    let started = std::time::Instant::now();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    assert!(
        started.elapsed() < Duration::from_millis(2_500),
        "cut at the 1 s budget, not after the 3 s answer: {:?}",
        started.elapsed()
    );
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn a_row_older_than_24_hours_still_gets_one_attempt_then_gives_up_max_age_with_the_last_error_in_the_audit(
) {
    let w = world().await;
    let server = mcp_server_with(wiremock::ResponseTemplate::new(500)).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "o-1", "x", false).await;
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    // the first attempt happens although the row is already past the window; the decision runs only after it
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(tool_calls(&server).await.len(), 1, "one attempt was made");
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("max_age"));
    let a = admin_audits(&w.pool).await;
    assert!(
        a[0].3.contains(
            "outcome=gave_up:max_age attempts=1 result_included=false last_error=http_500"
        ),
        "{}",
        a[0].3
    );
    // control: a 23-hour-old row keeps retrying
    finished(&w, "chan", "o-2", "x", false).await;
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '23 hours' WHERE delivered_at IS NULL AND gave_up_at IS NULL").execute(&w.pool).await.unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
}

#[tokio::test]
async fn include_result_sends_the_truncated_text_survives_the_follow_up_nulling_and_is_audited() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        None,
        json!({"kubeclaw.on_task_complete": {"include_result": true}}),
    )
    .await;
    grant(&w, "chan").await;
    let long: String = "\u{20ac}".repeat(20_000);
    finished(&w, "chan", "r-1", &long, false).await;
    // the online follow-up turn nulls task.result_content before the worker's tick: the snapshot must not depend on it
    sqlx::query("UPDATE task SET result_content = NULL")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let args = tool_calls(&server).await[0].0["params"]["arguments"].clone();
    assert_eq!(args["result"].as_str().unwrap().chars().count(), 16_000);
    assert_eq!(args["result_truncated"], true);
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, &args).unwrap();
    assert!(admin_audits(&w.pool).await[0]
        .3
        .ends_with("result_included=true"));
    assert_eq!(
        row_state(&w.pool).await.4,
        None,
        "the snapshot is nulled once delivered"
    );
    // the manifest turned the flag off after enqueue: nothing is sent and the audit says so
    finished(&w, "chan", "r-2", "short result", false).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = '{}'::jsonb")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let args = tool_calls(&server).await[1].0["params"]["arguments"].clone();
    assert!(args.get("result").is_none() && args.get("result_truncated").is_none());
    assert!(admin_audits(&w.pool).await[1]
        .3
        .ends_with("result_included=false"));
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_event_outbox WHERE result_text IS NOT NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        left, 0,
        "a snapshot the manifest no longer wants is nulled on delivery too"
    );
}

#[tokio::test]
async fn an_unverified_channel_still_delivers_but_withholds_the_declared_claims_and_says_so() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        Some(json!({"email": true, "username": true, "groups": true})),
        json!({}),
    )
    .await;
    grant(&w, "chan-u").await;
    finished(&w, "chan-u", "u-1", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let claims = w
        .ring
        .verifying_only()
        .verify_identity(&bearer(&tool_calls(&server).await[0].1), "notifier")
        .unwrap();
    assert_eq!(
        claims.channel_verified,
        Some(false),
        "positive control: the trust claim is there"
    );
    assert!(
        claims.email.is_none() && claims.username.is_none() && claims.groups.is_none(),
        "D4: withheld on an unverified channel"
    );
    assert_eq!(claims.purpose.as_deref(), Some("task_event"));
}

#[tokio::test]
async fn an_oversized_identity_retries_as_identity_too_large_until_max_age() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        Some(json!({"email": true})),
        json!({}),
    )
    .await;
    grant(&w, "chan").await;
    finished(&w, "chan", "z-1", "x", false).await;
    let mut tiny = w.deps.clone();
    tiny.identity_token_max_bytes = 10;
    assert_eq!(deliver_pass(&tiny).await.unwrap(), only(0, 1, 0));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("identity_too_large")
    );
    assert!(tool_calls(&server).await.is_empty());
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&tiny).await.unwrap(), only(0, 0, 1));
    assert!(admin_audits(&w.pool).await[0].3.contains(
        "outcome=gave_up:max_age attempts=2 result_included=false last_error=identity_too_large"
    ));
}

#[tokio::test]
async fn a_failing_notifier_neither_touches_the_task_nor_holds_back_another_capability() {
    let w = world().await;
    let bad = mcp_server_with(wiremock::ResponseTemplate::new(500)).await;
    let good = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &bad.uri(), &[HOOK], None, json!({})).await;
    register(&w.pool, "mailer", &good.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    common::grant_both(&w.pool, &w.alice, "chan", "capability:mailer").await;
    let id = finished(&w, "chan", "i-1", "x", false).await;
    let snapshot = || {
        sqlx::query_as::<_, (String, String, i32)>(
            "SELECT status, delivery_status, delivery_attempts FROM task WHERE id = $1",
        )
        .bind(id.0)
        .fetch_one(&w.pool)
    };
    let before = snapshot().await.unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(1, 1, 0),
        "mailer delivered, notifier retried, in the same pass"
    );
    assert_eq!(
        snapshot().await.unwrap(),
        before,
        "status, delivery_status and delivery_attempts are the follow-up path's, untouched"
    );
    assert_eq!(before.0, "completed");
    assert_eq!(before.1, "pending");
    let states: Vec<(String, bool)> = sqlx::query_as(
        "SELECT capability, delivered_at IS NOT NULL FROM task_event_outbox ORDER BY capability",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        states,
        vec![
            ("mailer".to_string(), true),
            ("notifier".to_string(), false)
        ]
    );
    assert_eq!(
        good.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains("tools/call"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_row_whose_task_is_not_terminal_gives_up_defensively() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    let conv = load_or_create_conversation(&w.pool, "chan", "conv-1")
        .await
        .unwrap();
    let running = match task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "scanner",
            external_id: "run-1",
            principal: w.alice,
            channel_instance: "chan",
            conversation_ref: "conv-1",
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "d",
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
        o => panic!("{o:?}"),
    };
    sqlx::query("INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) VALUES (gen_random_uuid(), $1, $2, 'notifier', 'completed', now())")
        .bind(running.0).bind(w.alice.0).execute(&w.pool).await.unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 0, 1));
    assert_eq!(
        row_state(&w.pool).await.1.as_deref(),
        Some("task_not_terminal")
    );
    assert!(tool_calls(&server).await.is_empty());
}

#[tokio::test]
async fn a_lost_lease_drops_the_result_and_writes_no_audit_row_and_no_second_delivery() {
    let w = world().await;
    // a slow notifier, so another worker can take the row while the call is in flight
    let server = mcp_server_with(Delayed(ok_reply(), Duration::from_millis(1200))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "l-1", "x", false).await;
    let steal = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        sqlx::query("UPDATE task_event_outbox SET leased_until = now() + interval '1 hour'")
            .execute(&w.pool)
            .await
            .unwrap();
    };
    let (report, _) = tokio::join!(deliver_pass(&w.deps), steal);
    assert_eq!(
        report.unwrap(),
        PassReport {
            dropped: 1,
            ..Default::default()
        }
    );
    let (_, _, delivered, gave_up, ..) = row_state(&w.pool).await;
    assert!(
        delivered.is_none() && gave_up.is_none(),
        "the mark was refused: someone else owns the row"
    );
    assert!(
        admin_audits(&w.pool).await.is_empty(),
        "no audit row for a dropped result"
    );
    // the new owner's lease expires: the row is delivered (and audited) exactly once
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(admin_audits(&w.pool).await.len(), 1);
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), PassReport::default());
}

#[tokio::test]
async fn a_delivered_mark_and_its_audit_row_commit_together() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "a-1", "x", false).await;
    // Make the terminal audit insert fail (the policy engine's own `invoke` rows are untouched): the mark must roll back with it.
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_task_event CHECK (via IS DISTINCT FROM 'task_event')").execute(&w.pool).await.unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            errors: 1,
            ..Default::default()
        }
    );
    assert!(
        row_state(&w.pool).await.2.is_none(),
        "an audit failure rolls the mark back"
    );
    assert!(admin_audits(&w.pool).await.is_empty());
    // with the audit working again and the lease expired, the row is delivered and audited together
    sqlx::query("ALTER TABLE authz_audit DROP CONSTRAINT no_task_event")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(admin_audits(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn the_spawned_worker_delivers_on_its_own_and_survives_idle_passes() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    let handle = spawn_task_event_worker(w.deps.clone(), Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(200)).await; // idle passes first
    finished(&w, "chan", "w-1", "x", false).await;
    let mut delivered = false;
    for _ in 0..100 {
        if row_state(&w.pool).await.2.is_some() {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
    assert!(
        delivered,
        "the loop delivered the row without a manual pass"
    );
    assert_eq!(tool_calls(&server).await.len(), 1);
}

/// A policy engine whose every call fails: the persistent internal error of the authorize step.
struct BrokenPolicy;
#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for BrokenPolicy {
    async fn authorize(
        &self,
        _req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        Err(anyhow::anyhow!("policy store down"))
    }
    async fn effective_grants(
        &self,
        _p: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        Err(anyhow::anyhow!("policy store down"))
    }
}

#[tokio::test]
async fn a_persistent_internal_error_progresses_the_row_and_reaches_max_age_dropping_the_snapshot()
{
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        None,
        json!({"kubeclaw.on_task_complete": {"include_result": true}}),
    )
    .await;
    grant(&w, "chan").await;
    finished(&w, "chan", "x-1", "some result", false).await;
    let mut broken = w.deps.clone();
    broken.policy = Arc::new(BrokenPolicy);
    // (a) the error is a retry: attempts up, next attempt in the future, snapshot kept, nothing sent
    assert_eq!(
        deliver_pass(&broken).await.unwrap(),
        PassReport {
            errors: 1,
            ..Default::default()
        }
    );
    let (attempts, err, delivered, gave_up, text, next) = row_state(&w.pool).await;
    assert_eq!(
        (
            attempts,
            err.as_deref(),
            delivered.is_none(),
            gave_up.is_none()
        ),
        (1, Some("internal_error"), true, true)
    );
    assert_eq!(text.as_deref(), Some("some result"));
    assert!(next > Utc::now(), "backoff scheduled");
    assert!(tool_calls(&server).await.is_empty());
    // (b) past 24 h the same error gives the row up and nulls the snapshot
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&broken).await.unwrap(), only(0, 0, 1));
    let (_, err, _, gave_up, text, _) = row_state(&w.pool).await;
    assert_eq!(
        (err.as_deref(), gave_up.is_some(), text),
        (Some("max_age"), true, None)
    );
    let a = admin_audits(&w.pool).await;
    assert_eq!(a.len(), 1);
    assert!(
        a[0].3.contains(
            "outcome=gave_up:max_age attempts=2 result_included=false last_error=internal_error"
        ),
        "{}",
        a[0].3
    );
    assert!(tool_calls(&server).await.is_empty());
}

fn reply_with_notice(is_error: bool, notice: serde_json::Value) -> EchoId {
    reply(
        json!({"content": [{"type": "text", "text": "ok"}], "isError": is_error, "_meta": {"kubeclaw/notice": notice}}),
    )
}

/// (capability, hook, channel_instance, conversation_ref, text, dedupe_key) of every queued notice.
type NoticeRow = (String, String, String, String, String, String);
async fn queued(pool: &PgPool) -> Vec<NoticeRow> {
    sqlx::query_as("SELECT capability, hook, channel_instance, conversation_ref, text, dedupe_key FROM hook_notice ORDER BY created_at, id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn notice_audits(
    pool: &PgPool,
) -> Vec<(String, String, String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'notice:%' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_notice_from_an_ok_result_is_queued_for_the_tasks_conversation_and_the_delivery_is_judged_as_before(
) {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(false, json!("scan found 3 issues"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "scan found 3 issues", false).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(1, 0, 0),
        "an ok result is delivered exactly as without a notice"
    );
    let (event_id,): (Uuid,) = sqlx::query_as("SELECT event_id FROM task_event_outbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        queued(&w.pool).await,
        vec![(
            "notifier".to_string(),
            "kubeclaw/on_task_complete".to_string(),
            "chan".to_string(),
            "conv-1".to_string(),
            "scan found 3 issues".to_string(),
            format!("event:{event_id}:notifier"),
        )]
    );
    assert_eq!(
        notice_audits(&w.pool).await,
        vec![(
            "notice:notifier".to_string(),
            "allow".to_string(),
            "notice_queued".to_string(),
            None,
            Some("channel:chan".to_string())
        )]
    );
}

/// S6-4: the system API channel has no adapter, so a notice for one of its tasks is not queued (as `turn::notice` and the parked-notice
/// path already skip it); the delivery itself is judged as usual, and an ordinary channel's twin task queues its notice.
#[tokio::test]
async fn a_notice_for_a_task_of_the_api_channel_is_not_queued_but_an_ordinary_channels_is() {
    let w = world().await;
    kubeclaw_store::registry::ensure_api_channel(&w.pool)
        .await
        .unwrap();
    let server = mcp_server_with(reply_with_notice(false, json!("all done"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    let api = kubeclaw_store::registry::API_CHANNEL_INSTANCE;
    common::grant_both(&w.pool, &w.alice, api, "capability:notifier").await;
    widen_unverified_ceiling(&w.pool, "capability:notifier").await; // the API channel is unverified
    grant(&w, "chan").await;
    finished(&w, api, "ext-api", "done", false).await;
    finished(&w, "chan", "ext-chan", "done", false).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(2, 0, 0),
        "both deliveries succeed"
    );
    let rows = queued(&w.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].2, "chan");
}

#[tokio::test]
async fn a_failed_task_notifies_too() {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(false, json!("task failed"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-bad", "boom", true).await; // the TASK's own result is an error: event status `failed`
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(queued(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn an_iserror_result_queues_its_notice_once_and_still_retries() {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(true, json!("could not notify"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "x", false).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 1, 0),
        "an isError hook result retries exactly as before"
    );
    assert_eq!(
        queued(&w.pool).await.len(),
        1,
        "the notice is honoured on an isError result (D11)"
    );
    make_due(&w.pool).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 1, 0),
        "retried again"
    );
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    assert_eq!(
        queued(&w.pool).await.len(),
        1,
        "the redelivery's dedupe key absorbs the repeats"
    );
    assert_eq!(
        notice_audits(&w.pool).await.len(),
        1,
        "and writes no further audit row"
    );
    let (attempts, ..) = row_state(&w.pool).await;
    assert_eq!(attempts, 3, "positive control: three attempts were made");
    assert_eq!(tool_calls(&server).await.len(), 3);
}

#[tokio::test]
async fn non_string_and_empty_notices_are_ignored() {
    for v in [
        json!(5),
        serde_json::Value::Null,
        json!({}),
        json!(true),
        json!([]),
        json!(""),
        json!("  \u{200B}\n"),
    ] {
        let w = world().await;
        let server = mcp_server_with(reply_with_notice(false, v.clone())).await;
        register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
        grant(&w, "chan").await;
        finished(&w, "chan", "ext-1", "x", false).await;
        assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0), "{v}");
        assert!(queued(&w.pool).await.is_empty(), "{v}");
    }
}

#[tokio::test]
async fn a_transport_error_or_a_timeout_queues_no_notice() {
    let w = world().await;
    let server = mcp_server_with(wiremock::ResponseTemplate::new(500)).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        None,
        json!({"kubeclaw.on_task_complete": {"budget_secs": 1}}),
    )
    .await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "x", false).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 1, 0),
        "a 500 is a retry"
    );
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("http_500"));
    assert!(
        queued(&w.pool).await.is_empty(),
        "no result came back, so there is no notice"
    );
    // a timeout: the notice-carrying answer arrives after the 1 s budget
    let slow = mcp_server_with(Delayed(
        reply_with_notice(false, json!("too late")),
        Duration::from_secs(3),
    ))
    .await;
    sqlx::query("UPDATE capability_manifest SET endpoint = $1 WHERE name = 'notifier'")
        .bind(slow.uri())
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 1, 0),
        "a timeout is a retry"
    );
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("timeout"));
    assert!(
        queued(&w.pool).await.is_empty(),
        "a timed-out call yields no notice"
    );
    // positive control: the same world with a healthy notifier does queue
    let ok = mcp_server_with(reply_with_notice(false, json!("n"))).await;
    sqlx::query("UPDATE capability_manifest SET endpoint = $1 WHERE name = 'notifier'")
        .bind(ok.uri())
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(queued(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn an_iserror_result_that_is_given_up_on_still_queued_its_notice_exactly_once() {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(true, json!("could not notify"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(0, 1, 0));
    sqlx::query("UPDATE task_event_outbox SET occurred_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 0, 1),
        "past the window the event is given up, as without a notice"
    );
    assert_eq!(row_state(&w.pool).await.1.as_deref(), Some("max_age"));
    assert_eq!(
        queued(&w.pool).await.len(),
        1,
        "the notice was queued once across both attempts"
    );
    assert_eq!(
        tool_calls(&server).await.len(),
        2,
        "positive control: two attempts reached the capability"
    );
}

#[tokio::test]
async fn a_task_whose_conversation_was_erased_enqueues_no_notice() {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(false, json!("n"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "x", false).await;
    sqlx::query("UPDATE task SET conversation_ref = 'erased:5f0f0c52-2a3a-4a54-9f3e-0a52c0a8d9a1'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(1, 0, 0),
        "the event is still delivered"
    );
    assert!(
        queued(&w.pool).await.is_empty(),
        "the placeholder conversation gets no notice"
    );
    // positive control: an intact conversation does
    finished(&w, "chan", "ext-2", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(queued(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn an_enqueue_failure_does_not_change_the_delivery_outcome() {
    let w = world().await;
    let server = mcp_server_with(reply_with_notice(false, json!("n"))).await;
    register(&w.pool, "notifier", &server.uri(), &[HOOK], None, json!({})).await;
    grant(&w, "chan").await;
    finished(&w, "chan", "ext-1", "x", false).await;
    sqlx::query("DROP TABLE hook_notice")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(1, 0, 0),
        "delivered despite the failed enqueue"
    );
    let (_, err, delivered, gave_up, ..) = row_state(&w.pool).await;
    assert!((err, gave_up) == (None, None) && delivered.is_some());
}

#[tokio::test]
async fn a_job_completed_by_its_output_sends_the_replacement_text_to_an_include_result_hook() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK],
        None,
        json!({"kubeclaw.on_task_complete": {"include_result": true}}),
    )
    .await;
    grant(&w, "chan").await;
    let conv = load_or_create_conversation(&w.pool, "chan", "conv-1")
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let ext = task::job_external_id(id);
    let CreateOutcome::Created(row) = task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: "slow",
            external_id: &ext,
            principal: w.alice,
            channel_instance: "chan",
            conversation_ref: "conv-1",
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "background tool slow",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap() else {
        panic!("created")
    };
    kubeclaw_store::task_output::stage_chunk(
        &w.pool,
        row.id,
        0,
        b"THE SPILLED FILE CONTENT",
        1 << 20,
    )
    .await
    .unwrap();
    kubeclaw_store::task_output::finish_output(&w.pool, row.id)
        .await
        .unwrap();
    let replacement = json!([{"type": "text", "text": kubeclaw_coordinator::task::background_text::OUTPUT_RESULT_TEXT}]);
    let too_large = json!([{"type": "text", "text": "tool exited 0: tool output too large"}]);
    task::complete_task_preferring_output(
        &w.pool,
        "job",
        "slow",
        &ext,
        &too_large,
        true,
        Some(&replacement),
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    let args = tool_calls(&server).await[0].0["params"]["arguments"].clone();
    assert_eq!(
        args["status"], "completed",
        "the replacement made the task completed"
    );
    assert_eq!(
        args["result"],
        kubeclaw_coordinator::task::background_text::OUTPUT_RESULT_TEXT
    );
    assert!(
        !args.to_string().contains("SPILLED"),
        "the file's bytes never reach the hook: {args}"
    );
}

// ---------- mandatory scope: docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.11 ----------

#[tokio::test]
async fn on_task_complete_stays_grant_scoped_when_a_guard_hook_of_the_same_capability_is_all() {
    let w = world().await;
    let server = mcp_server_with(ok_reply()).await;
    // the same capability serves a mandatory on_tool_result guard; a scope seeded on on_task_complete itself is inert
    register(
        &w.pool,
        "notifier",
        &server.uri(),
        &[HOOK, "kubeclaw.on_tool_result"],
        None,
        json!({"kubeclaw.on_tool_result": {"scope": "all"}, HOOK: {"scope": "all"}}),
    )
    .await;
    finished(&w, "chan", "n-1", "x", false).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        only(0, 0, 1),
        "no grant: skipped, never called, whatever the sibling hook's scope"
    );
    assert!(tool_calls(&server).await.is_empty());
    // positive control: with the exact grant the same capability is called
    grant(&w, "chan").await;
    finished(&w, "chan", "n-2", "x", false).await;
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), only(1, 0, 0));
    assert_eq!(tool_calls(&server).await.len(), 1);
}

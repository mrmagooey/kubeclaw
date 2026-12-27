//! Callers of a capability with `upstream` (docs/specs/2026-11-09-v2-capability-upstream.md sections 5 and 7): turn listing, turn
//! calls and the health prober resolve the broker target, mint no identity token and send nothing KubeClaw-minted (the gateway `/mcp`
//! route is covered in gateway_pipeline.rs). A damaged stored value fails closed with no network call.

mod common;

use common::upstream_stub;
use common::{
    done, result_text, rich_deps, slow_task_meta, task_world, tool, tool_call, turn_ctx,
    RecordingSink,
};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::capability::probe::{probe_once, ProbeConfig};
use kubeclaw_coordinator::capability::{CallContext, DEFAULT_TARGET_BROKER_BASE};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::{run_turn, CallResult, CapabilityClient, FakeCapability, HttpMcpClient};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const ENDPOINT: &str = "https://mcp.example.com/v1/mcp?k=1";

/// The world of `task_world` (user alice granted `capability:echo`, channel chan-1, conversation c1) with `echo` re-pointed at ENDPOINT
/// and routed through the catalog entry `mcp-static`.
async fn upstream_world() -> (PgPool, kubeclaw_test_support::Guard, common::TaskWorld) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let w = task_world(&pool, json!({"tasks": true}), true).await;
    set_upstream(&pool, Some(json!({"credential": "mcp-static"}))).await;
    (pool, g, w)
}

async fn set_upstream(pool: &PgPool, upstream: Option<Value>) {
    sqlx::query("UPDATE capability_manifest SET endpoint = $1, upstream = $2 WHERE name = 'echo'")
        .bind(ENDPOINT)
        .bind(upstream)
        .execute(pool)
        .await
        .unwrap();
}

fn search_fake(meta: Option<Value>) -> Arc<FakeCapability> {
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "found it"}]),
            is_error: false,
            structured_content: None,
        },
    );
    let f = FakeCapability::new(vec![tool("search")], results);
    Arc::new(match meta {
        Some(m) => f.with_meta("search", m),
        None => f,
    })
}

async fn run_search(
    pool: &PgPool,
    w: &common::TaskWorld,
    caps: Arc<dyn CapabilityClient>,
    conv_ref: &str,
    id: &str,
) -> String {
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(id, "echo__search", json!({"q": "x"})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        caps,
        Arc::new(RecordingSink::default()),
    );
    let ctx = turn_ctx(pool, w.principal, "chan-1", conv_ref).await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
    result_text(&llm.requests()[1], id)
}

async fn tasks(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_turn_lists_and_calls_an_upstream_capability_by_its_broker_target_with_nothing_kubeclaw_minted(
) {
    let (pool, _g, w) = upstream_world().await;
    // Declare a delegable use, as the control test does: a Direct path would then carry a delegation, so `[None, None]` discriminates.
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(json!({"tasks": true, "llm": true}))
        .execute(&pool)
        .await
        .unwrap();
    let fake = search_fake(Some(slow_task_meta("Scan-1", 3600, "full scan")));
    let seen = run_search(&pool, &w, fake.clone(), "c1", "tu-1").await;
    assert_eq!(
        seen, "found it",
        "no task handle line: the kubeclaw/task result key is ignored"
    );
    let want = format!("{DEFAULT_TARGET_BROKER_BASE}/mcp-static/v1/mcp?k=1");
    assert_eq!(
        fake.calls(),
        vec![
            (want.clone(), String::new(), String::new()),
            (want, String::new(), "search".to_string())
        ],
        "listing and call: broker URL, NO identity token"
    );
    assert_eq!(fake.delegations(), vec![None, None]);
    assert_eq!(
        fake.contexts()[0].1,
        CallContext {
            call_timeout: Some(Duration::from_secs(120)),
            ..CallContext::default()
        },
        "only the effective call timeout is set; nothing kubeclaw-minted"
    );
    assert_eq!(fake.user_credential_tokens_for_tests()[0].1, None);
    assert_eq!(
        tasks(&pool).await,
        0,
        "R4: an upstream capability starts no task"
    );
}

async fn declare_uses(pool: &PgPool, uses: Value) {
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(uses)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_model_turn_call_carries_tasks_allowed_true() {
    let (pool, _g, w) = upstream_world().await;
    set_upstream(&pool, None).await;
    declare_uses(&pool, json!({"tasks": true, "llm": true})).await;
    let fake = search_fake(None);
    run_search(&pool, &w, fake.clone(), "c1", "tu-1").await;
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].1.tasks_allowed, Some(true));
    assert_eq!(ctxs[0].1.meta().unwrap()["kubeclaw/tasks_allowed"], json!(true));
}

#[tokio::test]
async fn a_scheduled_turn_call_carries_true() {
    let (pool, _g, w) = upstream_world().await;
    set_upstream(&pool, None).await;
    declare_uses(&pool, json!({"tasks": true, "llm": true})).await;
    let fake = search_fake(None);
    let llm = Arc::new(FakeLlm::scripted(vec![tool_call("tu-1", "echo__search", json!({"q": "x"})), done()]));
    let deps = rich_deps(pool.clone(), llm, fake.clone(), Arc::new(RecordingSink::default()));
    let mut ctx = turn_ctx(&pool, w.principal, "chan-1", "c1").await;
    ctx.kind = kubeclaw_coordinator::turn::TurnKind::Scheduled;
    tokio::time::timeout(Duration::from_secs(30), run_turn(&deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].1.tasks_allowed, Some(true));
}

#[tokio::test]
async fn a_capability_without_uses_tasks_gets_no_key() {
    let (pool, _g, w) = upstream_world().await;
    set_upstream(&pool, None).await;
    declare_uses(&pool, json!({"llm": true})).await;
    let fake = search_fake(None);
    run_search(&pool, &w, fake.clone(), "c1", "tu-1").await;
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].1.tasks_allowed, None);
    assert!(ctxs[0].1.meta().unwrap().get("kubeclaw/tasks_allowed").is_none());
}

#[tokio::test]
async fn an_upstream_target_gets_no_key_and_no_handle_is_read() {
    let (pool, _g, w) = upstream_world().await;
    declare_uses(&pool, json!({"tasks": true, "llm": true})).await;
    let fake = search_fake(Some(slow_task_meta("Scan-1", 3600, "full scan")));
    run_search(&pool, &w, fake.clone(), "c1", "tu-1").await;
    let ctxs = fake.contexts();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].1.tasks_allowed, None);
    assert_eq!(ctxs[0].1.meta(), None, "nothing is sent to an upstream target");
    assert_eq!(tasks(&pool).await, 0, "the handle in the result is not read");
}

#[tokio::test]
async fn control_the_same_result_meta_starts_a_task_for_a_direct_capability() {
    let (pool, _g, w) = upstream_world().await;
    set_upstream(&pool, None).await;
    // `tasks` alone is not a delegable use, so declare one that is: the Direct call then carries a delegation.
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(json!({"tasks": true, "llm": true}))
        .execute(&pool)
        .await
        .unwrap();
    let fake = search_fake(Some(slow_task_meta("Scan-1", 3600, "full scan")));
    let seen = run_search(&pool, &w, fake.clone(), "c1", "tu-1").await;
    assert!(seen.contains("task ") && seen.contains("started"), "{seen}");
    assert_eq!(tasks(&pool).await, 1);
    let calls = fake.calls();
    assert_eq!(calls[0].0, ENDPOINT, "Direct: the registered endpoint");
    assert!(
        !calls[0].1.is_empty(),
        "Direct: an identity token is presented"
    );
    assert!(
        fake.delegations()[1].is_some(),
        "Direct: uses are declared, so a delegation is presented"
    );
}

#[tokio::test]
async fn a_damaged_stored_upstream_fails_closed_with_no_dial_and_never_falls_back_to_direct() {
    let (pool, _g, w) = upstream_world().await;
    for bad in [
        json!({"credential": ""}),
        json!({"credential": 7}),
        json!("mcp-static"),
    ] {
        set_upstream(&pool, Some(bad.clone())).await;
        let fake = search_fake(None);
        let policy = SqlPolicyEngine::new(pool.clone());
        let ctx = turn_ctx(&pool, w.principal, "chan-1", "c1").await;
        let visible = visible_tool_list(
            &pool,
            &policy,
            &ctx,
            &[],
            fake.as_ref(),
            Some(&KeyRing::generate("k")),
            Duration::from_secs(60),
            &CapabilityHealth::disabled(),
        )
        .await
        .unwrap();
        assert!(
            visible.iter().all(|v| !v.name.starts_with("echo__")),
            "{bad}: the capability is unavailable"
        );
        assert!(
            fake.calls().is_empty(),
            "{bad}: not dialled at all: {:?}",
            fake.calls()
        );
    }
    // Positive control: the same capability with a VALID credential IS dialled by the same fake.
    set_upstream(&pool, Some(json!({"credential": "mcp-static"}))).await;
    let fake = search_fake(None);
    let policy = SqlPolicyEngine::new(pool.clone());
    let ctx = turn_ctx(&pool, w.principal, "chan-1", "c1").await;
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        fake.as_ref(),
        Some(&KeyRing::generate("k")),
        Duration::from_secs(60),
        &CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(visible.iter().any(|v| v.name == "echo__search") && !fake.calls().is_empty());
    // The same through the real client and a stub: the stub sees nothing.
    let (base, stub) = upstream_stub::spawn().await;
    let client = Arc::new(
        HttpMcpClient::new(Duration::from_secs(5)).with_broker(base, KeyRing::generate("k1")),
    );
    set_upstream(&pool, Some(json!({"credential": ""}))).await;
    let policy = SqlPolicyEngine::new(pool.clone());
    let ctx = turn_ctx(&pool, w.principal, "chan-1", "c1").await;
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        client.as_ref(),
        Some(&KeyRing::generate("k")),
        Duration::from_secs(60),
        &CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(visible.iter().all(|v| !v.name.starts_with("echo__")));
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    // Positive control: with a valid credential the same client and stub ARE used.
    set_upstream(&pool, Some(json!({"credential": "mcp-static"}))).await;
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        client.as_ref(),
        Some(&KeyRing::generate("k")),
        Duration::from_secs(60),
        &CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(visible.iter().any(|v| v.name == "echo__search") && !stub.seen().is_empty());
}

#[tokio::test]
async fn a_real_turn_through_a_stub_broker_lists_calls_and_ends_the_session_with_clean_requests() {
    let (pool, _g, w) = upstream_world().await;
    let (base, stub) = upstream_stub::spawn().await;
    let ring = KeyRing::generate("k1");
    let client: Arc<dyn CapabilityClient> =
        Arc::new(HttpMcpClient::new(Duration::from_secs(5)).with_broker(base, ring.clone()));
    stub.set_result_meta(
        json!({"kubeclaw/task": {"external_id": "x", "deadline_seconds": 60, "description": "d"}}),
    );
    let seen_text = run_search(&pool, &w, client, "c1", "tu-1").await;
    assert_eq!(
        seen_text, "found it",
        "the SSE tools/call answer reached the model, no task line"
    );
    assert_eq!(tasks(&pool).await, 0);
    let seen = stub.seen();
    let posts: Vec<String> = seen
        .iter()
        .filter(|s| s.method == "POST")
        .map(|s| s.rpc_method.clone().unwrap())
        .collect();
    assert_eq!(
        posts,
        vec![
            "initialize",
            "notifications/initialized",
            "tools/list",
            "initialize",
            "notifications/initialized",
            "tools/call"
        ],
        "one listing session then one call session"
    );
    for s in &seen {
        assert_eq!(
            (s.path.as_str(), s.query.as_deref()),
            ("/mcp-static/v1/mcp", Some("k=1"))
        );
        assert!(s.header("authorization").is_none(), "{s:?}");
        assert_eq!(
            s.kubeclaw_headers(),
            vec!["x-kubeclaw-token".to_string()],
            "{s:?}"
        );
        let c = ring.verify(s.header("x-kubeclaw-token").unwrap()).unwrap();
        assert_eq!(c.creds, vec!["mcp-static".to_string()]);
    }
    let call = seen
        .iter()
        .find(|s| s.rpc_method.as_deref() == Some("tools/call"))
        .unwrap();
    assert_eq!(
        call.body["params"]["_meta"],
        json!({"progressToken": call.body["id"].clone()}),
        "only the progress token, no kubeclaw/* key: {call:?}"
    );
    assert!(call.body["id"].is_number(), "{call:?}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while stub.seen().iter().filter(|s| s.method == "DELETE").count() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both sessions are ended with a DELETE");
}

#[tokio::test]
async fn a_broker_refusal_during_the_listing_omits_the_tools_and_the_stub_saw_the_route() {
    let (pool, _g, w) = upstream_world().await;
    let (base, stub) = upstream_stub::spawn().await;
    stub.refuse_with(403);
    let client =
        HttpMcpClient::new(Duration::from_secs(5)).with_broker(base, KeyRing::generate("k1"));
    let policy = SqlPolicyEngine::new(pool.clone());
    let ctx = turn_ctx(&pool, w.principal, "chan-1", "c1").await;
    let visible = visible_tool_list(
        &pool,
        &policy,
        &ctx,
        &[],
        &client,
        Some(&KeyRing::generate("k")),
        Duration::from_secs(60),
        &CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    assert!(visible.iter().all(|v| !v.name.starts_with("echo__")));
    assert!(
        !stub.seen().is_empty(),
        "positive control: the route was dialled and refused"
    );
}

#[tokio::test]
async fn the_prober_probes_the_same_broker_url_and_never_calls_a_tool() {
    let (pool, _g, _w) = upstream_world().await;
    let (base, stub) = upstream_stub::spawn().await;
    let ring = KeyRing::generate("k1");
    let client = HttpMcpClient::new(Duration::from_secs(5)).with_broker(base, ring.clone());
    let health = CapabilityHealth::new(pool.clone());
    let cfg = ProbeConfig {
        timeout: Duration::from_secs(3),
        ..ProbeConfig::default()
    };
    probe_once(&pool, &health, &client, &ring, &cfg)
        .await
        .unwrap();
    health.wait_for_writes().await;
    let seen = stub.seen();
    let posts: Vec<String> = seen
        .iter()
        .filter(|s| s.method == "POST")
        .map(|s| s.rpc_method.clone().unwrap())
        .collect();
    assert_eq!(
        posts,
        vec!["initialize", "notifications/initialized", "tools/list"],
        "never tools/call"
    );
    for s in &seen {
        assert_eq!(
            (s.path.as_str(), s.query.as_deref()),
            ("/mcp-static/v1/mcp", Some("k=1"))
        );
        assert!(s.header("authorization").is_none());
        assert_eq!(s.kubeclaw_headers(), vec!["x-kubeclaw-token".to_string()]);
    }
    let row = kubeclaw_store::capability_health::get(&pool, "echo")
        .await
        .unwrap()
        .expect("a health row was written");
    assert_eq!(row.status, "healthy", "{row:?}");
}

// ---- a disabled principal ----

#[tokio::test]
async fn a_disabled_user_cannot_call_an_upstream_capability_in_a_turn() {
    let (pool, _g, w) = upstream_world().await;
    // Positive control: the active user's call reaches the capability.
    let fake = search_fake(None);
    assert_eq!(
        run_search(&pool, &w, fake.clone(), "c1", "tu-1").await,
        "found it"
    );
    assert!(fake.calls().iter().any(|(_, _, tool)| tool == "search"));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&pool)
        .await
        .unwrap();
    let fake = search_fake(None);
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("tu-2", "echo__search", json!({"q": "x"})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm,
        fake.clone(),
        Arc::new(RecordingSink::default()),
    );
    let ctx = turn_ctx(&pool, w.principal, "chan-1", "c2").await;
    // The turn may be refused outright or the call refused inside it; either way no tools/call reaches the capability.
    let _ = tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang");
    assert!(
        fake.calls().iter().all(|(_, _, tool)| tool.is_empty()),
        "no call reached the capability: {:?}",
        fake.calls()
    );
}

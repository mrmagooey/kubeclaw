//! Issue #102: the model's `tool_use` arguments are checked against the tool's declared schema (a registry tool's
//! `args_json_schema`, a capability's `inputSchema`) before anything is dispatched. A violating call never reaches the
//! capability / Job runner and the model receives an `isError` tool_result naming the violation; a valid call in the
//! same turn does reach it (positive control for every absence assertion).

mod common;

use common::{grant_both as grant, seed_capability};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool, RouteOutcome};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(id)
    .bind(username)
    .bind(format!("{username}@example.com"))
    .execute(pool)
    .await
    .expect("insert user");
    PrincipalId(id)
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        // D4 (docs/specs/2026-09-29-v2-unverified-ceiling.md, spec delta
        // 2): this file's test channels never tested verification/ceiling
        // -- restriction behavior. Registered as 'oidc_jwt' (verified) so
        // the new unverified-channel cap in `SqlPolicyEngine::authorize()`
        // does not apply here, keeping every existing assertion in this
        // file testing exactly what it always did.
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'oidc_jwt', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

fn test_ctx(
    conversation: kubeclaw_coordinator::ids::ConversationId,
    principal: PrincipalId,
    channel_instance: &str,
) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal,
        channel_instance: channel_instance.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId("t-1".to_string()),
    }
}

fn call_then_end(id: &str, name: &str, arguments: serde_json::Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments,
        },
        StreamEvent::End {
            stop_reason: "tool_use".to_string(),
        },
    ]
}

fn done() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

struct World {
    deps: TurnDeps,
    ctx: Option<TurnContext>,
    llm: Arc<FakeLlm>,
    jobs: Arc<FakeJobRunner>,
    fake: Arc<FakeCapability>,
    _pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
}

async fn world(script: Vec<Vec<StreamEvent>>) -> World {
    let (pool, guard) = test_pool().await;
    let principal = insert_user(&pool, "val").await;
    insert_channel(&pool, "chan-v").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-v", "capability:rag").await;
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ('fetch', $1, 'fetch', $2, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(format!("registry.example/fetch@sha256:{}", "0".repeat(64)))
    .bind(serde_json::json!({"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}))
    .execute(&pool)
    .await
    .expect("insert tool_manifest");
    grant(&pool, &principal, "chan-v", "tool:fetch").await;

    let conv = load_or_create_conversation(&pool, "chan-v", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-v");
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: serde_json::json!([{"type": "text", "text": "found it"}]),
            is_error: false,
            structured_content: None,
        },
    );
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool {
            name: "search".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "required": ["q"]
            }),
            title: None,
            output_schema: None,
            annotations: None,
        }],
        results,
    ));
    let llm = Arc::new(FakeLlm::scripted(script));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    let deps = TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy: Arc::new(SqlPolicyEngine::new(pool.clone())),
        llm: llm.clone(),
        jobs: jobs.clone(),
        outbound: Arc::new(NoopSink),
        builtins: vec![],
        capabilities: fake.clone(),
        keyring: Some(KeyRing::generate("test")),
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    };
    World {
        deps,
        ctx: Some(ctx),
        llm,
        jobs,
        fake,
        _pool: pool,
        _guard: guard,
    }
}

async fn run(w: &mut World) {
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(
            &w.deps,
            w.ctx.take().expect("run once"),
            Some("hi".to_string()),
            Vec::new(),
        ),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

fn tool_calls(fake: &FakeCapability) -> usize {
    fake.calls()
        .iter()
        .filter(|(_, _, t)| t == "search")
        .count()
}

/// What the model saw in its LAST request, as one string (tool_result blocks included).
fn last_wire(llm: &FakeLlm) -> String {
    serde_json::to_string(&llm.requests().last().expect("an LLM request").messages).unwrap()
}

#[tokio::test]
async fn a_capability_call_with_wrongly_typed_arguments_never_reaches_the_capability() {
    let mut w = world(vec![
        call_then_end("bad", "rag__search", serde_json::json!({"q": 7})),
        call_then_end("good", "rag__search", serde_json::json!({"q": "ok"})),
        done(),
    ])
    .await;
    run(&mut w).await;

    // Positive control: the valid call DID reach the capability; only it did.
    assert_eq!(tool_calls(&w.fake), 1, "calls: {:?}", w.fake.calls());
    // The model was told why the first call was refused (request 1 = the one after the bad call).
    let after_bad = serde_json::to_string(&w.llm.requests()[1].messages).unwrap();
    assert!(
        after_bad.contains("do not match its input schema") && after_bad.contains("/q"),
        "{after_bad}"
    );
    assert!(last_wire(&w.llm).contains("found it"));
}

#[tokio::test]
async fn a_capability_call_missing_a_required_argument_is_refused() {
    let mut w = world(vec![
        call_then_end("bad", "rag__search", serde_json::json!({})),
        done(),
    ])
    .await;
    run(&mut w).await;
    assert_eq!(tool_calls(&w.fake), 0);
    // Probe check: the fake does record calls (the listing is one).
    assert!(!w.fake.calls().is_empty());
    assert!(last_wire(&w.llm).contains("required"));
}

#[tokio::test]
async fn a_registry_tool_call_with_invalid_arguments_never_starts_a_job() {
    let mut w = world(vec![
        call_then_end("bad", "fetch", serde_json::json!({"count": "many"})),
        call_then_end("good", "fetch", serde_json::json!({"count": 2})),
        done(),
    ])
    .await;
    run(&mut w).await;
    // Positive control: exactly the valid call reached the runner.
    assert_eq!(
        w.jobs.received_for("fetch").len(),
        1,
        "{}",
        last_wire(&w.llm)
    );
    let after_bad = serde_json::to_string(&w.llm.requests()[1].messages).unwrap();
    assert!(
        after_bad.contains("do not match its input schema"),
        "{after_bad}"
    );
}

struct NoopSink;

#[async_trait::async_trait]
impl OutboundSink for NoopSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _turn_id: &str,
        _text: &str,
        _error: Option<String>,
        _rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
}

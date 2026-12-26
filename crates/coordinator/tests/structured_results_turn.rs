//! C5 structured results through the turn loop (C5-1, C5-2): a structured-only result reaches the model as one JSON text
//! block, an `outputSchema` mismatch becomes the fixed `capability_error`, and a huge payload is cut at render time.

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
    sink: Arc<RecSink>,
    _pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
}

fn tool_with(output_schema: Option<serde_json::Value>) -> McpTool {
    McpTool {
        name: "search".to_string(),
        description: "d".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        title: None,
        output_schema,
        annotations: None,
    }
}

async fn world(script: Vec<Vec<StreamEvent>>, tool: McpTool, result: CallResult) -> World {
    let (pool, guard) = test_pool().await;
    let principal = insert_user(&pool, "val").await;
    insert_channel(&pool, "chan-v").await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    grant(&pool, &principal, "chan-v", "capability:rag").await;
    let conv = load_or_create_conversation(&pool, "chan-v", "thread-1")
        .await
        .unwrap();
    let ctx = test_ctx(conv, principal, "chan-v");
    let fake = Arc::new(FakeCapability::new(
        vec![tool],
        HashMap::from([("search".to_string(), result)]),
    ));
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(RecSink::default());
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
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: fake,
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
        sink,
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

/// What the model saw in its LAST request, as one string (tool_result blocks included).
fn last_wire(llm: &FakeLlm) -> String {
    serde_json::to_string(&llm.requests().last().expect("an LLM request").messages).unwrap()
}

fn result(content: serde_json::Value, structured: Option<serde_json::Value>) -> CallResult {
    CallResult {
        content,
        is_error: false,
        structured_content: structured,
    }
}

#[tokio::test]
async fn turn_model_sees_structured_only_result_as_json_text() {
    let mut w = world(
        vec![
            call_then_end("c1", "rag__search", serde_json::json!({})),
            done(),
        ],
        tool_with(Some(
            serde_json::json!({"type": "object", "required": ["n"]}),
        )),
        result(
            serde_json::json!([]),
            Some(serde_json::json!({"n": 7, "tag": "x"})),
        ),
    )
    .await;
    run(&mut w).await;
    let wire = last_wire(&w.llm);
    assert!(wire.contains(r#"{\"n\":7,\"tag\":\"x\"}"#), "{wire}");
    assert!(w.sink.failures().is_empty());
}

#[tokio::test]
async fn turn_schema_mismatch_is_a_capability_error() {
    let mut w = world(
        vec![
            call_then_end("c1", "rag__search", serde_json::json!({})),
            done(),
        ],
        tool_with(Some(
            serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
        )),
        result(
            serde_json::json!([{"type": "text", "text": "ok"}]),
            Some(serde_json::json!({"n": "SECRET-VALUE"})),
        ),
    )
    .await;
    run(&mut w).await;
    let wire = last_wire(&w.llm);
    assert!(
        wire.contains("tool returned structured content that does not match its output schema"),
        "{wire}"
    );
    assert!(
        !wire.contains("SECRET-VALUE") && !wire.contains("\"ok\""),
        "{wire}"
    );
    assert_eq!(
        w.sink.failures(),
        vec![("rag__search".to_string(), "capability_error".to_string())]
    );
}

#[tokio::test]
async fn huge_structured_content_is_cut_at_render_time() {
    let big = "x".repeat(900_000);
    let mut w = world(
        vec![
            call_then_end("c1", "rag__search", serde_json::json!({})),
            done(),
        ],
        tool_with(None),
        result(
            serde_json::json!([]),
            Some(serde_json::json!({"blob": big})),
        ),
    )
    .await;
    run(&mut w).await;
    let wire = last_wire(&w.llm);
    assert!(
        wire.contains("chars elided"),
        "the render-time cut must apply"
    );
    assert!(
        wire.len() < 200_000,
        "the model request stays inside the render budget: {}",
        wire.len()
    );
}

#[derive(Default)]
struct RecSink {
    failures: std::sync::Mutex<Vec<(String, String)>>,
}

impl RecSink {
    fn failures(&self) -> Vec<(String, String)> {
        self.failures.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl OutboundSink for RecSink {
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
        rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.failures.lock().unwrap().extend(
            rich.tool_failures
                .iter()
                .map(|f| (f.tool.clone(), f.code.clone())),
        );
        Ok(RouteOutcome::Delivered)
    }
}

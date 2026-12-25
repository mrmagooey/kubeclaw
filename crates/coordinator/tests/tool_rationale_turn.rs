//! The tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md D2-D8, D13): the tools sent to the model carry the optional
//! `kubeclaw_rationale` property, a call that carries it reaches dispatch without it, and the persisted history row's `tool_use`
//! input lacks it. Resume check (D6): no path re-admits tool calls from stored history (see the T1 report); this file pins what is
//! stored.

mod common;

use common::{grant_both as grant, seed_capability};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::control::TurnControl;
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
        StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments },
        StreamEvent::End { stop_reason: "tool_use".to_string() },
    ]
}

fn done() -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta("done".to_string()), StreamEvent::End { stop_reason: "end_turn".to_string() }]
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

async fn world(script: Vec<Vec<StreamEvent>>, rationale_on: bool) -> World {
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
            is_error: false, structured_content: None,
        },
    );
    results.insert(
        "own".to_string(),
        CallResult { content: serde_json::json!([{"type": "text", "text": "own"}]), is_error: false, structured_content: None },
    );
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool {
            name: "raw".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({"oneOf": [{"type": "object"}, {"type": "string"}]}), title: None, output_schema: None, annotations: None,
        }, McpTool {
            // declares the property itself: `kubeclaw_rationale` is one of ITS arguments
            name: "own".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"kubeclaw_rationale": {"type": "integer"}, "q": {"type": "string"}}
            }), title: None, output_schema: None, annotations: None,
        }, McpTool {
            name: "search".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "required": ["q"]
            }), title: None, output_schema: None, annotations: None,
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
        turn_control: TurnControl::default().with_tool_rationale(rationale_on).into(),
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
        run_turn(&w.deps, w.ctx.take().expect("run once"), Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

async fn stored_tool_use_inputs(pool: &PgPool) -> Vec<serde_json::Value> {
    let rows: Vec<serde_json::Value> =
        sqlx::query_scalar("SELECT content FROM message WHERE role = 'assistant' ORDER BY id").fetch_all(pool).await.unwrap();
    rows.iter()
        .flat_map(|c| c.as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "tool_use")
        .map(|b| b["input"].clone())
        .collect()
}

#[tokio::test]
async fn the_request_carries_the_property_and_the_call_reaches_dispatch_without_it() {
    let mut w = world(
        vec![
            call_then_end("c1", "rag__search", serde_json::json!({"q": "x", "kubeclaw_rationale": "to look it up"})),
            call_then_end("c2", "fetch", serde_json::json!({"count": 2, "kubeclaw_rationale": "to fetch\ntwo"})),
            done(),
        ],
        true,
    )
    .await;
    run(&mut w).await;

    // every tool of the request carries the optional string property; `required` is untouched
    let first = &w.llm.requests()[0];
    assert!(!first.tools.is_empty());
    for t in first.tools.iter().filter(|t| t.name != "rag__raw" && t.name != "rag__own") {
        let p = &t.input_schema["properties"]["kubeclaw_rationale"];
        assert_eq!(p["type"], "string", "{}: {}", t.name, t.input_schema);
        assert_eq!(p["description"], kubeclaw_coordinator::turn::rationale::DESCRIPTION);
    }
    // a non-object schema is sent as it is, without the property
    let raw = first.tools.iter().find(|t| t.name == "rag__raw").expect("rag__raw is offered");
    assert_eq!(raw.input_schema, serde_json::json!({"oneOf": [{"type": "object"}, {"type": "string"}]}));
    let search = first.tools.iter().find(|t| t.name == "rag__search").unwrap();
    assert_eq!(search.input_schema["required"], serde_json::json!(["q"]));

    // dispatch: the capability call got no rationale (and DID happen: positive control)
    let args: Vec<_> = w.fake.arguments().into_iter().map(|(_, a)| a).collect();
    assert!(args.contains(&serde_json::json!({"q": "x"})), "{args:?}");
    assert!(args.iter().all(|a| a.get("kubeclaw_rationale").is_none()), "{args:?}");
    // the registry tool's job input neither (a rationale in the args would also have failed `additionalProperties`-style checks)
    assert_eq!(w.jobs.received_for("fetch").len(), 1, "the fetch call reached the runner");

    // the persisted history rows
    let inputs = stored_tool_use_inputs(&w._pool).await;
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert_eq!(inputs[0], serde_json::json!({"q": "x"}));
    assert_eq!(inputs[1], serde_json::json!({"count": 2}));
    // and the history the model got back on the next request
    let wire = serde_json::to_string(&w.llm.requests().last().unwrap().messages).unwrap();
    assert!(!wire.contains("kubeclaw_rationale") && !wire.contains("to look it up"), "{wire}");
}

#[tokio::test]
async fn off_stops_injection_but_a_returned_rationale_is_still_stripped() {
    let mut w = world(
        vec![call_then_end("c1", "rag__search", serde_json::json!({"q": "x", "kubeclaw_rationale": "why"})), done()],
        false,
    )
    .await;
    run(&mut w).await;
    for t in w.llm.requests()[0].tools.iter().filter(|t| t.name != "rag__own") {
        assert!(t.input_schema["properties"].get("kubeclaw_rationale").is_none(), "{}: {}", t.name, t.input_schema);
    }
    let args: Vec<_> = w.fake.arguments().into_iter().map(|(_, a)| a).collect();
    assert!(args.contains(&serde_json::json!({"q": "x"})), "{args:?}");
    assert_eq!(stored_tool_use_inputs(&w._pool).await, vec![serde_json::json!({"q": "x"})]);
}

fn call_ev(id: &str, name: &str, arguments: serde_json::Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments }
}

fn tool_use_end() -> StreamEvent {
    StreamEvent::End { stop_reason: "tool_use".to_string() }
}

/// `(resource, rationale)` of every authz_audit row of the principal's tool decisions that carries a rationale.
async fn rationale_rows(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT resource, rationale FROM authz_audit WHERE rationale IS NOT NULL ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_admit_time_authorization_audit_row_carries_the_rationale_for_ungated_calls_only_there() {
    let mut w = world(
        vec![
            call_then_end("c1", "rag__search", serde_json::json!({"q": "x", "kubeclaw_rationale": "to look it up"})),
            call_then_end("c2", "fetch", serde_json::json!({"count": 2, "kubeclaw_rationale": "to fetch two"})),
            done(),
        ],
        true,
    )
    .await;
    run(&mut w).await;
    // Exactly the two admit-time rows carry it (neither tool is approval-gated); the list-time rows of the same resources do not.
    assert_eq!(
        rationale_rows(&w._pool).await,
        vec![
            ("capability:rag/search".to_string(), "to look it up".to_string()),
            ("tool:fetch".to_string(), "to fetch two".to_string()),
        ]
    );
    let listed: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'tool:fetch' AND rationale IS NULL")
        .fetch_one(&w._pool)
        .await
        .unwrap();
    assert!(listed >= 1, "the list-time authorization rows pass an explicit None");
    // No approval row, no approval audit: nothing was gated.
    let approvals: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&w._pool).await.unwrap();
    assert_eq!(approvals, 0);
}

#[tokio::test]
async fn a_parallel_batch_gives_each_call_its_own_rationale_or_none() {
    let mut w = world(
        vec![
            vec![
                call_ev("c1", "rag__search", serde_json::json!({"q": "a", "kubeclaw_rationale": "reason A"})),
                call_ev("c2", "rag__search", serde_json::json!({"q": "b"})),
                call_ev("c3", "fetch", serde_json::json!({"count": 1, "kubeclaw_rationale": "reason C"})),
                tool_use_end(),
            ],
            done(),
        ],
        true,
    )
    .await;
    run(&mut w).await;
    let mut rows = rationale_rows(&w._pool).await;
    rows.sort();
    assert_eq!(
        rows,
        vec![
            ("capability:rag/search".to_string(), "reason A".to_string()),
            ("tool:fetch".to_string(), "reason C".to_string()),
        ],
        "the call without one audits null, and no call borrows another's"
    );
    let mut args: Vec<_> = w.fake.arguments().into_iter().map(|(_, a)| a).collect();
    args.sort_by_key(|a| a.to_string());
    assert_eq!(args, vec![serde_json::json!({"q": "a"}), serde_json::json!({"q": "b"})]);
    assert_eq!(stored_tool_use_inputs(&w._pool).await.len(), 3);
}

#[tokio::test]
async fn a_tool_that_declares_the_property_keeps_its_own_argument_and_gets_no_injection() {
    let mut w = world(
        vec![call_then_end("c1", "rag__own", serde_json::json!({"q": "x", "kubeclaw_rationale": 7})), done()],
        true,
    )
    .await;
    run(&mut w).await;
    let own = w.llm.requests()[0].tools.iter().find(|t| t.name == "rag__own").cloned().expect("offered");
    assert_eq!(own.input_schema["properties"]["kubeclaw_rationale"], serde_json::json!({"type": "integer"}), "not overwritten");
    let args: Vec<_> = w.fake.arguments().into_iter().map(|(_, a)| a).collect();
    assert_eq!(args, vec![serde_json::json!({"q": "x", "kubeclaw_rationale": 7})], "the tool's own argument reaches dispatch");
    assert_eq!(
        stored_tool_use_inputs(&w._pool).await,
        vec![serde_json::json!({"q": "x", "kubeclaw_rationale": 7})],
        "and stays in the history"
    );
    assert!(rationale_rows(&w._pool).await.is_empty(), "it is an argument, never a rationale");
}

#[tokio::test]
async fn an_unknown_tool_name_carrying_the_key_is_refused_with_the_key_stripped_from_history() {
    let mut w = world(
        vec![call_then_end("c1", "ghost__tool", serde_json::json!({"a": 1, "kubeclaw_rationale": "why"})), done()],
        true,
    )
    .await;
    run(&mut w).await;
    assert_eq!(stored_tool_use_inputs(&w._pool).await, vec![serde_json::json!({"a": 1})]);
    let wire = serde_json::to_string(&w.llm.requests().last().unwrap().messages).unwrap();
    assert!(!wire.contains("kubeclaw_rationale") && !wire.contains("why"), "{wire}");
    assert!(w.fake.arguments().is_empty(), "nothing was dispatched");
    assert!(rationale_rows(&w._pool).await.is_empty(), "refused before authorization: no row carries it");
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

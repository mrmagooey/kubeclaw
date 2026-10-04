//! Turn-loop regression: a built-in's `Ok` value must reach the model as text.
//! `kubeclaw/schedule_turn` / `list_schedules` return raw JSON; before the
//! turn loop wrapped non-MCP-shaped built-in results the model saw `null`
//! (unit tests called the handlers directly and never noticed). Fixtures
//! mirror `read_message.rs` (this repo's per-test-file convention).

use kubeclaw_coordinator::ids::{ConversationId, TurnId};
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::schedule::{ListSchedulesBuiltin, ScheduleTurnBuiltin};
use kubeclaw_coordinator::turn::read_message::ReadMessageBuiltin;
use kubeclaw_coordinator::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{FakeCapability, RouteOutcome};
use kubeclaw_store::conversation::{append_message, load_or_create_conversation};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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

async fn insert_tool(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool).await.expect("insert tool_manifest");
}

async fn grant_role(
    pool: &PgPool,
    subject_kind: &str,
    subject_id: &str,
    verb: &str,
    resource: &str,
) -> Uuid {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .expect("insert role_binding");
    role_id
}

async fn grant(pool: &PgPool, principal: &PrincipalId, channel_instance: &str, resource: &str) {
    grant_role(pool, "user", &principal.0.to_string(), "invoke", resource).await;
    grant_role(
        pool,
        "channel_instance",
        channel_instance,
        "invoke",
        resource,
    )
    .await;
}

async fn setup_conv(pool: &PgPool, chan: &str) -> (PrincipalId, ConversationId) {
    let principal = insert_user(pool, chan).await;
    insert_channel(pool, chan).await;
    let conv = load_or_create_conversation(pool, chan, "thread-1")
        .await
        .expect("load_or_create_conversation");
    (principal, conv)
}

fn turn_ctx(
    conv: ConversationId,
    principal: PrincipalId,
    chan: &str,
    turn_id: &str,
) -> TurnContext {
    TurnContext {
        conversation: conv,
        principal,
        channel_instance: chan.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: TurnId(turn_id.to_string()),
    }
}

fn read_message_builtin(pool: &PgPool) -> ReadMessageBuiltin {
    ReadMessageBuiltin::new(
        pool.clone(),
        Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        64_000,
    )
}

#[derive(Default)]
struct RecordingSink {
    ended: Mutex<Option<(String, Option<String>)>>,
}

#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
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
        text: &str,
        error: Option<String>,
    ) -> anyhow::Result<RouteOutcome> {
        *self.ended.lock().unwrap() = Some((text.to_string(), error));
        Ok(RouteOutcome::Delivered)
    }
}

fn deps_with(pool: &PgPool, llm: Arc<FakeLlm>, outbound: Arc<RecordingSink>) -> TurnDeps {
    TurnDeps {
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound,
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 64_000,
        live_turns: Default::default(),
        oidc: None,
        matrix: None,
        signed_webhook: None,
    }
}

async fn run(deps: &TurnDeps, ctx: TurnContext, user_message: &str) {
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(deps, ctx, Some(user_message.to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error -- failures surface via send_end");
}

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args,
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

fn done() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

/// The text of the `tool_result` block answering `tool_use_id` in `req`.
fn result_text(req: &kubeclaw_coordinator::llm::CompletionRequest, tool_use_id: &str) -> String {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == tool_use_id)
        .unwrap_or_else(|| panic!("no tool_result for {tool_use_id}: {:?}", req.messages))
        ["content"]
        .as_str()
        .expect("tool_result content is a string")
        .to_string()
}

#[tokio::test]
async fn the_model_sees_the_schedule_id_and_the_list_not_null() {
    let (pool, _container) = test_pool().await;
    let (alice, conv) = setup_conv(&pool, "chan-a").await;
    grant(&pool, &alice, "chan-a", "tool:kubeclaw/schedule_turn").await;
    grant(&pool, &alice, "chan-a", "tool:kubeclaw/list_schedules").await;

    let at = (chrono::Utc::now() + chrono::Duration::hours(6)).to_rfc3339();
    let fake = Arc::new(FakeLlm::scripted(vec![
        tool_call(
            "c1",
            "kubeclaw/schedule_turn",
            serde_json::json!({"payload": "hello later", "at": at}),
        ),
        tool_call("c2", "kubeclaw/list_schedules", serde_json::json!({})),
        done(),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.builtins = vec![
        Arc::new(ScheduleTurnBuiltin::new(pool.clone())),
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
    ];
    run(&deps, turn_ctx(conv, alice, "chan-a", "t-1"), "go").await;

    let row_id: String = sqlx::query_scalar("SELECT id::text FROM schedule")
        .fetch_one(&pool)
        .await
        .expect("exactly one schedule was created");

    let reqs = fake.requests();
    let created = result_text(&reqs[1], "c1");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&created)
            .expect("schedule_turn result is JSON text")["schedule_id"],
        row_id.as_str(),
        "schedule_turn's result must reach the model, not null: {created}"
    );
    let listed = result_text(&reqs[2], "c2");
    let listed: serde_json::Value =
        serde_json::from_str(&listed).expect("list_schedules result is JSON text");
    assert_eq!(listed["schedules"][0]["id"], row_id.as_str(), "{listed}");
    assert_eq!(listed["schedules"][0]["status"], "active", "{listed}");
}

/// Control: `read_message` already returns the MCP shape, so the turn loop
/// must leave it untouched (its text reaches the model as-is, not as a
/// JSON-serialised `{"content": ...}` blob).
#[tokio::test]
async fn an_already_mcp_shaped_builtin_result_is_not_double_wrapped() {
    let (pool, _container) = test_pool().await;
    let (alice, conv) = setup_conv(&pool, "chan-a").await;
    insert_tool(&pool, "echo_tool").await;
    grant(&pool, &alice, "chan-a", "tool:kubeclaw/read_message").await;
    grant(&pool, &alice, "chan-a", "tool:echo_tool").await;
    append_message(
        &pool,
        conv,
        "assistant",
        &serde_json::json!([{"type": "tool_use", "id": "tu-x", "name": "echo_tool", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    let row_id = append_message(
        &pool,
        conv,
        "tool",
        &serde_json::json!([{"type": "tool_result", "tool_use_id": "tu-x", "content": "secret-payload", "is_error": false}]),
        None,
    )
    .await
    .unwrap();

    let fake = Arc::new(FakeLlm::scripted(vec![
        tool_call(
            "c1",
            "kubeclaw/read_message",
            serde_json::json!({"message_id": row_id}),
        ),
        done(),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = deps_with(&pool, fake.clone(), sink.clone());
    deps.builtins = vec![Arc::new(read_message_builtin(&pool))];
    run(&deps, turn_ctx(conv, alice, "chan-a", "t-1"), "go").await;

    let text = result_text(&fake.requests()[1], "c1");
    assert!(text.contains("secret-payload"), "{text}");
    assert!(
        !text.contains("\"content\"") && !text.starts_with('{'),
        "an MCP-shaped result must not be wrapped a second time: {text}"
    );
}

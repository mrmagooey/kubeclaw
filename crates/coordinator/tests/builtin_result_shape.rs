//! Turn-loop regression: a built-in's `Ok` value must reach the model as text.
//! `kubeclaw/schedule_turn` / `list_schedules` return raw JSON; before the
//! turn loop wrapped non-MCP-shaped built-in results the model saw `null`
//! (unit tests called the handlers directly and never noticed).

mod common;

use common::{grant_role, insert_channel, insert_user, test_deps, turn_ctx};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::schedule::{ListSchedulesBuiltin, ScheduleTurnBuiltin};
use kubeclaw_coordinator::turn::read_message::ReadMessageBuiltin;
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_store::conversation::append_message;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-a";

async fn insert_tool(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

/// Grants `invoke` on `resource` to the user and to the channel (effective
/// access is grants intersected with the channel ceiling).
async fn grant(pool: &PgPool, principal: &PrincipalId, resource: &str) {
    grant_role(pool, "user", &principal.0.to_string(), "invoke", resource).await;
    grant_role(pool, "channel_instance", CHAN, "invoke", resource).await;
}

async fn setup(pool: &PgPool) -> (PrincipalId, TurnContext) {
    let principal = insert_user(pool, "alice").await;
    insert_channel(pool, CHAN).await;
    let ctx = turn_ctx(pool, principal, CHAN, "thread-1").await;
    (principal, ctx)
}

fn deps_with(
    pool: &PgPool,
    llm: Arc<FakeLlm>,
    builtins: Vec<Arc<dyn kubeclaw_coordinator::turn::tools::BuiltinTool>>,
) -> TurnDeps {
    let mut deps = test_deps(pool.clone());
    deps.llm = llm;
    deps.builtins = builtins;
    deps
}

async fn run(deps: &TurnDeps, ctx: TurnContext) {
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(deps, ctx, Some("go".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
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
    let (pool, _container) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool).await;
    grant(&pool, &alice, "tool:kubeclaw/schedule_turn").await;
    grant(&pool, &alice, "tool:kubeclaw/list_schedules").await;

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
    let deps = deps_with(
        &pool,
        fake.clone(),
        vec![
            Arc::new(ScheduleTurnBuiltin::new(pool.clone())),
            Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        ],
    );
    run(&deps, ctx).await;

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
    let (pool, _container) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool).await;
    let conv = ctx.conversation;
    insert_tool(&pool, "echo_tool").await;
    grant(&pool, &alice, "tool:kubeclaw/read_message").await;
    grant(&pool, &alice, "tool:echo_tool").await;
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
    let read_message = ReadMessageBuiltin::new(
        pool.clone(),
        Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        64_000,
    );
    let deps = deps_with(&pool, fake.clone(), vec![Arc::new(read_message)]);
    run(&deps, ctx).await;

    let text = result_text(&fake.requests()[1], "c1");
    assert!(text.contains("secret-payload"), "{text}");
    assert!(
        !text.contains("\"content\"") && !text.starts_with('{'),
        "an MCP-shaped result must not be wrapped a second time: {text}"
    );
}

//! Turn-loop tests for rich tool results (docs/specs/2026-10-05-v2-rich-results.md §11.2).
//! Every test drives `run_turn` + `FakeLlm` and asserts on the recorded
//! `CompletionRequest`s / the sink's recorded `send_end` -- NOT on the handler
//! (the G2 lesson: the rendering bug lived in the turn loop).

mod common;

use base64::Engine;
use common::{
    done, grant_both, insert_channel, insert_tool, insert_user, result_block, result_text,
    rich_deps, seed_capability, tool, tool_call, turn_ctx, RecordingSink,
};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_coordinator::{CallResult, FakeCapability};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-rich";
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// alice + a verified channel + capability `rich` (tool `show`) + a registry
/// tool `rich_job`, all granted through grants ∩ ceiling.
async fn setup(pool: &PgPool, conversation: &str) -> (PrincipalId, TurnContext) {
    let alice = insert_user(pool, "alice").await;
    insert_channel(pool, CHAN).await;
    seed_capability(pool, "rich", "http://rich.test/mcp", &[]).await;
    insert_tool(pool, "rich_job").await;
    for res in ["capability:rich", "tool:rich_job", "tool:rich_builtin"] {
        grant_both(pool, &alice, CHAN, res).await;
    }
    let ctx = turn_ctx(pool, alice, CHAN, conversation).await;
    (alice, ctx)
}

/// A second turn context in another conversation for the SAME principal.
async fn ctx_in(pool: &PgPool, p: PrincipalId, conversation: &str) -> TurnContext {
    turn_ctx(pool, p, CHAN, conversation).await
}

/// The MCP content every parity test returns: two text blocks and a user-only PNG.
fn mixed_content() -> Value {
    json!([
        {"type": "text", "text": "first"},
        {"type": "text", "text": "second"},
        {"type": "image", "data": b64(PNG), "mimeType": "image/png",
         "annotations": {"audience": ["user"]}},
    ])
}

const EXPECTED_MIXED_TEXT: &str = "first\nsecond\n[user-facing attachment: image/png, 12 bytes]";

struct StaticBuiltin(Value);

#[async_trait::async_trait]
impl BuiltinTool for StaticBuiltin {
    fn name(&self) -> &'static str {
        "rich_builtin"
    }
    fn description(&self) -> &'static str {
        "returns a fixed MCP result"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _: &TurnContext, _: Value, _: CallMeta) -> anyhow::Result<Value> {
        Ok(self.0.clone())
    }
}

fn capability_with(content: Value, is_error: bool) -> Arc<FakeCapability> {
    let mut results = HashMap::new();
    results.insert("show".to_string(), CallResult { content, is_error });
    Arc::new(FakeCapability::new(vec![tool("show")], results))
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

#[tokio::test]
async fn a_capability_a_builtin_and_a_job_render_the_same_text_to_the_model() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx_cap) = setup(&pool, "t-cap").await;
    let mcp = json!({"content": mixed_content(), "isError": false});

    // capability
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(mixed_content(), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx_cap).await;
    let from_capability = result_text(&llm.requests()[1], "c1");

    // built-in
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich_builtin", json!({})),
        done(),
    ]));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(json!([]), false),
        Arc::new(RecordingSink::default()),
    );
    deps.builtins = vec![Arc::new(StaticBuiltin(mcp.clone()))];
    run(&deps, ctx_in(&pool, alice, "t-builtin").await).await;
    let from_builtin = result_text(&llm.requests()[1], "c1");

    // registry Job
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich_job", json!({})),
        done(),
    ]));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(json!([]), false),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
        "rich_job".to_string(),
        JobResult::Ok(mcp),
    )])));
    run(&deps, ctx_in(&pool, alice, "t-job").await).await;
    let from_job = result_text(&llm.requests()[1], "c1");

    assert_eq!(
        from_capability, EXPECTED_MIXED_TEXT,
        "the second text block must not be dropped"
    );
    assert_eq!(from_builtin, from_capability, "built-in parity");
    assert_eq!(from_job, from_capability, "registry Job parity");
}

#[tokio::test]
async fn a_non_mcp_job_result_renders_as_json_text_not_null() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-plain").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich_job", json!({})),
        done(),
    ]));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(json!([]), false),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
        "rich_job".to_string(),
        JobResult::Ok(json!({"answer": 42})),
    )])));
    run(&deps, ctx).await;
    assert_eq!(result_text(&llm.requests()[1], "c1"), r#"{"answer":42}"#);
}

#[tokio::test]
async fn a_multi_block_capability_result_keeps_every_text_block() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-multi").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let cap = capability_with(
        json!([{"type":"text","text":"alpha"},{"type":"text","text":"beta"}]),
        false,
    );
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        cap,
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    assert_eq!(result_text(&llm.requests()[1], "c1"), "alpha\nbeta");
}

#[tokio::test]
async fn an_empty_and_a_non_array_capability_content_render_fixed_text() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _setup_ctx) = setup(&pool, "t-empty-setup").await;
    for (conv, content, want) in [
        ("t-e1", json!([]), "[no content]"),
        (
            "t-e2",
            json!("oops"),
            "[tool result had an unsupported shape]",
        ),
    ] {
        let llm = Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "rich__show", json!({})),
            done(),
        ]));
        let deps = rich_deps(
            pool.clone(),
            llm.clone(),
            capability_with(content, false),
            Arc::new(RecordingSink::default()),
        );
        run(&deps, ctx_in(&pool, alice, conv).await).await;
        assert_eq!(result_text(&llm.requests()[1], "c1"), want);
    }
}

#[tokio::test]
async fn an_error_result_keeps_is_error_and_its_text_reaches_the_model() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-err").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(json!([{"type":"text","text":"boom"}]), true),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    let block = result_block(&llm.requests()[1], "c1");
    assert_eq!(block["content"], "boom");
    assert_eq!(block["is_error"], true);
}

#[tokio::test]
async fn a_job_error_and_a_job_timeout_keep_is_error_through_the_normaliser() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _setup_ctx) = setup(&pool, "t-jerr-setup").await;
    for (conv, result, want) in [
        (
            "t-j1",
            JobResult::Error {
                exit_code: 3,
                stderr_tail: "bad".to_string(),
            },
            "tool exited 3: bad",
        ),
        ("t-j2", JobResult::Timeout, "tool timed out"),
    ] {
        let llm = Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "rich_job", json!({})),
            done(),
        ]));
        let mut deps = rich_deps(
            pool.clone(),
            llm.clone(),
            capability_with(json!([]), false),
            Arc::new(RecordingSink::default()),
        );
        deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
            "rich_job".to_string(),
            result,
        )])));
        run(&deps, ctx_in(&pool, alice, conv).await).await;
        let block = result_block(&llm.requests()[1], "c1");
        assert_eq!(block["content"], want);
        assert_eq!(block["is_error"], true);
    }
}

fn png_result(aud: Option<Value>) -> Value {
    let mut b = json!({"type": "image", "data": b64(PNG), "mimeType": "image/png"});
    if let Some(a) = aud {
        b["annotations"] = json!({"audience": a});
    }
    json!([b])
}

const IMAGE_PLACEHOLDER: &str = "[image: image/png, 12 bytes]";

#[tokio::test]
async fn the_model_gets_an_image_part_in_the_producing_turn_and_only_a_placeholder_on_replay() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-img").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(), // turn 1, second call
        done(), // turn 2
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(png_result(None), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    run(&deps, ctx_in(&pool, alice, "t-img").await).await; // same conversation

    let reqs = llm.requests();
    // Producing turn: [text placeholder, kubeclaw_image] -- the positive control
    // for the replay assertion below.
    let produced = result_block(&reqs[1], "c1");
    assert_eq!(
        produced["content"][0],
        json!({"type": "text", "text": IMAGE_PLACEHOLDER})
    );
    assert_eq!(
        produced["content"][1],
        json!({"type": "kubeclaw_image", "mime": "image/png", "data": b64(PNG)})
    );
    // Later turn, same conversation: the history row is a placeholder STRING.
    let replayed = result_block(&reqs[2], "c1");
    assert_eq!(replayed["content"], IMAGE_PLACEHOLDER);
    let wire = serde_json::to_string(&reqs[2].messages).unwrap();
    assert!(
        !wire.contains("kubeclaw_image") && !wire.contains(&b64(PNG)),
        "no image bytes on replay"
    );
    // And the database row itself carries no bytes.
    let stored: String =
        sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!stored.contains(&b64(PNG)));
}

#[tokio::test]
async fn a_provider_without_image_support_gets_only_the_placeholder() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-noimg").await;
    let llm = Arc::new(
        FakeLlm::scripted(vec![tool_call("c1", "rich__show", json!({})), done()]).without_images(),
    );
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(png_result(None), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    assert_eq!(
        result_block(&llm.requests()[1], "c1")["content"],
        IMAGE_PLACEHOLDER
    );
    assert!(!serde_json::to_string(&llm.requests()[1].messages)
        .unwrap()
        .contains(&b64(PNG)));
    // Positive control: the identical result through an image-capable provider DOES carry the part.
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2.clone(),
        capability_with(png_result(None), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps2, ctx_in(&pool, alice, "t-noimg-2").await).await;
    assert!(serde_json::to_string(&llm2.requests()[1].messages)
        .unwrap()
        .contains(&b64(PNG)));
}

#[tokio::test]
async fn a_user_only_png_never_reaches_the_model_and_a_model_png_does() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-uonly").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(png_result(Some(json!(["user"]))), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    let wire = serde_json::to_string(&llm.requests()[1].messages).unwrap();
    assert!(
        !wire.contains(&b64(PNG)) && !wire.contains("kubeclaw_image"),
        "user-only bytes leaked to the model"
    );
    assert_eq!(
        result_block(&llm.requests()[1], "c1")["content"],
        "[user-facing attachment: image/png, 12 bytes]"
    );
    // Positive control: the identical block without the audience IS shown.
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2.clone(),
        capability_with(png_result(None), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps2, ctx_in(&pool, alice, "t-uonly-2").await).await;
    assert!(serde_json::to_string(&llm2.requests()[1].messages)
        .unwrap()
        .contains(&b64(PNG)));
}

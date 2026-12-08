//! Turn-loop tests for rich tool results (docs/specs/2026-10-05-v2-rich-results.md §11.2).
//! Every test drives `run_turn` + `FakeLlm` and asserts on the recorded
//! `CompletionRequest`s / the sink's recorded `send_end` -- NOT on the handler
//! (the G2 lesson: the rendering bug lived in the turn loop).

mod common;

use base64::Engine;
use common::{
    done, grant_both, insert_channel, insert_tool, insert_user, next_outbound_end, result_block,
    result_text, rich_deps, seed_capability, tool, tool_call, turn_ctx, RecordingSink,
};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{CallResult, ConnectionRegistry, FakeCapability, RegistryOutboundSink};
use kubeclaw_proto::channel::{CoordinatorMsg, Features};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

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
    results.insert("show".to_string(), CallResult { content, is_error, structured_content: None });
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

fn sha_hex(b: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(b))
}

fn png_n(n: u8) -> Vec<u8> {
    let mut v = PNG.to_vec();
    v.extend_from_slice(&[n; 4]);
    v
}

fn image_block(bytes: &[u8], mime: &str, aud: Option<Value>) -> Value {
    let mut b = json!({"type": "image", "data": b64(bytes), "mimeType": mime});
    if let Some(a) = aud {
        b["annotations"] = json!({"audience": a});
    }
    b
}

async fn blob_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM blob")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn link_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message_attachment")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A live in-process channel with the given declared features, behind the REAL
/// `RegistryOutboundSink`. Returns the sink and the receiver the adapter would read.
fn live_channel(
    features: Features,
) -> (
    Arc<RegistryOutboundSink>,
    mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>,
) {
    let registry = Arc::new(ConnectionRegistry::new());
    let (tx, rx) = mpsc::channel(32);
    registry.attach(CHAN.to_string(), features, tx, "h".to_string());
    (Arc::new(RegistryOutboundSink::new(registry)), rx)
}

fn caps(attachments: bool, consulted_links: bool) -> Features {
    Features {
        streaming: true,
        attachments,
        consulted_links,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_user_only_png_is_stored_linked_delivered_and_never_shown_to_the_model() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-del").await;
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(
            json!([image_block(PNG, "image/png", Some(json!(["user"])))]),
            false,
        ),
        sink.clone(),
    );
    run(&deps, ctx).await;

    let end = sink.last_end();
    assert!(end.error.is_none());
    assert_eq!(end.rich.attachments.len(), 1);
    let a = &end.rich.attachments[0];
    assert_eq!(a.sha256, sha_hex(PNG));
    assert_eq!(a.uri, format!("blob:sha256:{}", sha_hex(PNG)));
    assert_eq!((a.mime.as_str(), a.size), ("image/png", PNG.len() as u64));
    // Stored, owned by the channel instance, linked to the FINAL assistant message.
    let owner: String =
        sqlx::query_scalar("SELECT channel_instance_id FROM blob WHERE sha256 = $1")
            .bind(&a.sha256)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner, CHAN);
    let (linked_msg, role): (i64, String) = sqlx::query_as(
        "SELECT m.id, m.role FROM message_attachment ma JOIN message m ON m.id = ma.message_id WHERE ma.sha256 = $1",
    )
    .bind(&a.sha256)
    .fetch_one(&pool)
    .await
    .unwrap();
    let last_assistant: i64 =
        sqlx::query_scalar("SELECT max(id) FROM message WHERE role = 'assistant'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((role.as_str(), linked_msg), ("assistant", last_assistant));
    // The model saw only the placeholder.
    let wire = serde_json::to_string(&llm.requests()[1].messages).unwrap();
    assert!(!wire.contains(&b64(PNG)) && !wire.contains("kubeclaw_image"));

    // Positive control: a model-only PNG is shown to the model and delivers NOTHING.
    let sink2 = Arc::new(RecordingSink::default());
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2.clone(),
        capability_with(json!([image_block(PNG, "image/png", None)]), false),
        sink2.clone(),
    );
    run(&deps2, ctx_in(&pool, alice, "t-del-2").await).await;
    assert!(sink2.last_end().rich.attachments.is_empty());
    assert!(serde_json::to_string(&llm2.requests()[1].messages)
        .unwrap()
        .contains(&b64(PNG)));
}

#[tokio::test]
async fn a_channel_without_the_attachments_feature_gets_the_note_not_the_attachment() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-gate-a").await;
    let script = || {
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "rich__show", json!({})),
            done(),
        ]))
    };
    let content = json!([image_block(PNG, "image/png", Some(json!(["user"])))]);

    let (sink, mut rx) = live_channel(caps(false, false));
    let deps = rich_deps(
        pool.clone(),
        script(),
        capability_with(content.clone(), false),
        sink.clone(),
    );
    sink.bind_turn(&ctx.turn_id.0, CHAN);
    run(&deps, ctx).await;
    let end = next_outbound_end(&mut rx).expect("an OutboundEnd reached the channel");
    assert!(
        end.attachments.is_empty(),
        "undeclared feature: no attachment on the wire"
    );
    assert_eq!(
        end.text,
        "done\n\n[1 attachment(s) not shown: this channel does not support attachments]"
    );

    // Positive control: a channel that DECLARES attachments gets the ref and no note.
    let (sink2, mut rx2) = live_channel(caps(true, false));
    let deps2 = rich_deps(
        pool.clone(),
        script(),
        capability_with(content, false),
        sink2.clone(),
    );
    let ctx2 = ctx_in(&pool, alice, "t-gate-b").await;
    sink2.bind_turn(&ctx2.turn_id.0, CHAN);
    run(&deps2, ctx2).await;
    let end2 = next_outbound_end(&mut rx2).expect("an OutboundEnd reached the channel");
    assert_eq!(end2.attachments.len(), 1);
    assert_eq!(end2.text, "done");
}

#[tokio::test]
async fn an_error_turn_stores_nothing_and_delivers_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-fail").await;
    let content = json!([image_block(PNG, "image/png", Some(json!(["user"])))]);
    // Only ONE scripted LLM turn: the second `complete()` errors, so the turn
    // fails AFTER the tool delivered a PNG into the turn's state.
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![tool_call(
        "c1",
        "rich__show",
        json!({}),
    )]));
    let deps = rich_deps(
        pool.clone(),
        llm,
        capability_with(content.clone(), false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    let end = sink.last_end();
    assert!(end.error.is_some(), "the turn must have failed");
    assert!(end.rich.attachments.is_empty() && end.rich.consulted_links.is_empty());
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (0, 0));

    // Positive control: the identical script that completes DOES store and link.
    let sink2 = Arc::new(RecordingSink::default());
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2,
        capability_with(content, false),
        sink2.clone(),
    );
    run(&deps2, ctx_in(&pool, alice, "t-fail-ok").await).await;
    assert_eq!(sink2.last_end().rich.attachments.len(), 1);
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (1, 1));
}

/// A provider whose first call emits a tool call and whose second SIGNALS that it
/// was reached and then never returns (so cancellation is driven by the signal,
/// not by a timer).
struct StallLlm {
    calls: std::sync::atomic::AtomicUsize,
    first: Vec<kubeclaw_coordinator::llm::StreamEvent>,
    reached: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::llm::LlmProvider for StallLlm {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let evs = self.first.clone();
            return Ok(Box::pin(futures::stream::iter(evs.into_iter().map(Ok))));
        }
        self.reached.notify_one(); // stores a permit if nobody is waiting yet
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_cancelled_turn_stores_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-cancel").await;
    let sink = Arc::new(RecordingSink::default());
    let reached = Arc::new(tokio::sync::Notify::new());
    let llm = Arc::new(StallLlm {
        calls: Default::default(),
        first: tool_call("c1", "rich__show", json!({})),
        reached: reached.clone(),
    });
    let cap = capability_with(
        json!([image_block(PNG, "image/png", Some(json!(["user"])))]),
        false,
    );
    let deps = rich_deps(pool.clone(), llm, cap.clone(), sink.clone());
    // Cancel exactly when the turn is stalled on its SECOND LLM call (what a
    // /cancel preemption does: the turn future is dropped). The 30 s timeout
    // is only a hang guard, never the cancellation trigger.
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            _ = run_turn(&deps, ctx, Some("go".into()), Vec::new()) => "finished",
            _ = reached.notified() => "cancelled",
        }
    })
    .await
    .expect("hang guard");
    assert_eq!(
        outcome, "cancelled",
        "the turn must have been stalled, not finished"
    );
    // Positive control: the tool really ran (and produced a user PNG) before the cancel.
    assert!(cap.calls().iter().any(|(_, _, t)| t == "show"));
    assert!(sink.ends().is_empty());
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (0, 0));
}

#[tokio::test]
async fn mismatched_and_unsafe_media_are_withheld_and_the_matching_png_is_stored() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-mime").await;
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
    let html = b"<html><script>alert(1)</script></html>";
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let bad = json!([
        image_block(PNG, "image/jpeg", Some(json!(["user"]))), // PNG bytes claimed as JPEG
        image_block(svg, "image/svg+xml", Some(json!(["user"]))),
        image_block(html, "text/html", Some(json!(["user"]))),
    ]);
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(bad, false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    assert_eq!(
        result_text(&llm.requests()[1], "c1"),
        ["[attachment withheld: type or size not allowed]"; 3].join("\n")
    );
    assert!(sink.last_end().rich.attachments.is_empty());
    assert_eq!(blob_count(&pool).await, 0);
    // Positive control: the matching PNG is stored.
    let sink2 = Arc::new(RecordingSink::default());
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let ok = json!([image_block(PNG, "image/png", Some(json!(["user"])))]);
    let deps2 = rich_deps(
        pool.clone(),
        llm2,
        capability_with(ok, false),
        sink2.clone(),
    );
    run(&deps2, ctx_in(&pool, alice, "t-mime-ok").await).await;
    assert_eq!(sink2.last_end().rich.attachments.len(), 1);
    assert_eq!(blob_count(&pool).await, 1);
}

#[tokio::test]
async fn the_per_turn_attachment_cap_delivers_ten_and_withholds_the_eleventh() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-cap11").await;
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let blocks: Vec<Value> = (0..11)
        .map(|n| image_block(&png_n(n), "image/png", Some(json!(["user"]))))
        .collect();
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(json!(blocks), false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    assert_eq!(sink.last_end().rich.attachments.len(), 10);
    assert_eq!(blob_count(&pool).await, 10);
    let text = result_text(&llm.requests()[1], "c1");
    assert_eq!(
        text.split('\n').next_back().unwrap(),
        "[attachment withheld: type or size not allowed]"
    );
}

#[tokio::test]
async fn the_per_turn_byte_cap_is_ten_mib_at_the_turn_level() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-bytes").await;
    let big = |n: u8| {
        let mut v = PNG.to_vec();
        v.resize(4 * 1024 * 1024, n);
        v
    };
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let blocks = json!([
        image_block(&big(1), "image/png", Some(json!(["user"]))),
        image_block(&big(2), "image/png", Some(json!(["user"]))),
        image_block(&big(3), "image/png", Some(json!(["user"]))), // 12 MiB cumulative > 10 MiB
    ]);
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(blocks, false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    assert_eq!(
        sink.last_end().rich.attachments.len(),
        2,
        "two 4 MiB blobs fit, the third does not"
    );
    assert_eq!(blob_count(&pool).await, 2);
    assert_eq!(
        result_text(&llm.requests()[1], "c1")
            .split('\n')
            .next_back()
            .unwrap(),
        "[attachment withheld: type or size not allowed]"
    );
}

#[tokio::test]
async fn the_same_user_png_from_a_capability_a_builtin_and_a_job_delivers_the_identical_attachment()
{
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _ctx) = setup(&pool, "t-parity-setup").await;
    let content = json!([image_block(PNG, "image/png", Some(json!(["user"])))]);
    let mcp = json!({"content": content, "isError": false});

    let run_source =
        |conv: &'static str, tool_name: &'static str, build: Box<dyn Fn(&mut TurnDeps)>| {
            let (pool, content) = (pool.clone(), content.clone());
            let sink = Arc::new(RecordingSink::default());
            let llm = Arc::new(FakeLlm::scripted(vec![
                tool_call("c1", tool_name, json!({})),
                done(),
            ]));
            async move {
                let mut deps = rich_deps(
                    pool.clone(),
                    llm,
                    capability_with(content, false),
                    sink.clone(),
                );
                build(&mut deps);
                run(&deps, ctx_in(&pool, alice, conv).await).await;
                sink.last_end().rich.attachments
            }
        };
    let from_cap = run_source("t-par-cap", "rich__show", Box::new(|_| {})).await;
    let m = mcp.clone();
    let from_builtin = run_source(
        "t-par-builtin",
        "rich_builtin",
        Box::new(move |d| {
            d.builtins = vec![Arc::new(StaticBuiltin(m.clone()))];
        }),
    )
    .await;
    let m = mcp.clone();
    let from_job = run_source(
        "t-par-job",
        "rich_job",
        Box::new(move |d| {
            d.jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
                "rich_job".to_string(),
                JobResult::Ok(m.clone()),
            )])));
        }),
    )
    .await;
    assert_eq!(
        from_cap.len(),
        1,
        "positive control: the capability delivered it"
    );
    assert_eq!(
        from_builtin, from_cap,
        "built-in delivers the identical AttachmentRef"
    );
    assert_eq!(
        from_job, from_cap,
        "registry Job delivers the identical AttachmentRef"
    );
}

fn link(uri: &str, title: &str) -> Value {
    json!({"type": "resource_link", "uri": uri, "title": title})
}

#[tokio::test]
async fn links_are_delivered_from_successful_calls_only_and_filtered_and_deduplicated() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-links").await;
    let sink = Arc::new(RecordingSink::default());
    // Two tools: `ok` succeeds (link A, a duplicate of A, a javascript: link),
    // `bad` reports isError with link B.
    let mut results = HashMap::new();
    results.insert(
        "ok".to_string(),
        CallResult {
            content: json!([
                link("https://example.com/a", "A"),
                link("https://example.com/a", "dup"),
                link("javascript:alert(1)", "evil")
            ]),
            is_error: false, structured_content: None,
        },
    );
    results.insert("bad".to_string(), CallResult {
        content: json!([{"type": "text", "text": "failed"}, link("https://example.com/b", "B")]),
        is_error: true, structured_content: None,
    });
    let cap = Arc::new(FakeCapability::new(vec![tool("ok"), tool("bad")], results));
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__ok", json!({})),
        tool_call("c2", "rich__bad", json!({})),
        done(),
    ]));
    let deps = rich_deps(pool.clone(), llm, cap, sink.clone());
    run(&deps, ctx).await;
    let links = sink.last_end().rich.consulted_links;
    assert_eq!(
        links.len(),
        1,
        "only A: B is from a failed call, dup collapsed, javascript: dropped"
    );
    assert_eq!(
        (links[0].uri.as_str(), links[0].title.as_str()),
        ("https://example.com/a", "A")
    );
}

#[tokio::test]
async fn consulted_links_reach_only_channels_that_declared_the_feature() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-lgate-a").await;
    let content = json!([link("https://example.com/a", "A")]);
    let script = || {
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "rich__show", json!({})),
            done(),
        ]))
    };

    let (sink, mut rx) = live_channel(caps(false, false));
    let deps = rich_deps(
        pool.clone(),
        script(),
        capability_with(content.clone(), false),
        sink.clone(),
    );
    sink.bind_turn(&ctx.turn_id.0, CHAN);
    run(&deps, ctx).await;
    assert!(next_outbound_end(&mut rx)
        .expect("an OutboundEnd reached the channel")
        .consulted_links
        .is_empty());

    let (sink2, mut rx2) = live_channel(caps(false, true));
    let deps2 = rich_deps(
        pool.clone(),
        script(),
        capability_with(content, false),
        sink2.clone(),
    );
    let ctx2 = ctx_in(&pool, alice, "t-lgate-b").await;
    sink2.bind_turn(&ctx2.turn_id.0, CHAN);
    run(&deps2, ctx2).await;
    let got = next_outbound_end(&mut rx2)
        .expect("an OutboundEnd reached the channel")
        .consulted_links;
    assert_eq!(
        got.len(),
        1,
        "positive control: the declaring channel receives the link"
    );
    assert_eq!(got[0].uri, "https://example.com/a");
}

#[tokio::test]
async fn hook_output_never_yields_a_delivery() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-hook").await;
    // A capability that offers `kubeclaw/on_turn_pre` and returns a user-audience PNG.
    // (Seed and grant exactly as `capability_hooks.rs` does for its on_turn_pre tests;
    // adjust the grant resource if that file's fixture differs.)
    seed_capability(
        &pool,
        "hooky",
        "http://hooky.test/mcp",
        &["kubeclaw/on_turn_pre"],
    )
    .await;
    grant_both(&pool, &alice, CHAN, "capability:hooky").await;
    let mut results = HashMap::new();
    results.insert(
        "kubeclaw/on_turn_pre".to_string(),
        CallResult {
            content: json!([image_block(PNG, "image/png", Some(json!(["user"])))]),
            is_error: false, structured_content: None,
        },
    );
    let cap = Arc::new(FakeCapability::new(
        vec![tool("kubeclaw/on_turn_pre")],
        results,
    ));
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let deps = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    run(&deps, ctx).await;
    assert!(
        cap.calls()
            .iter()
            .any(|(_, _, t)| t == "kubeclaw/on_turn_pre"),
        "the hook must actually have run (positive control for the absence below)"
    );
    assert!(sink.last_end().rich.attachments.is_empty());
    assert_eq!(blob_count(&pool).await, 0);
    // Positive control: the same block from a TOOL call is delivered.
    let sink2 = Arc::new(RecordingSink::default());
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2,
        capability_with(
            json!([image_block(PNG, "image/png", Some(json!(["user"])))]),
            false,
        ),
        sink2.clone(),
    );
    run(&deps2, ctx_in(&pool, alice, "t-hook-2").await).await;
    assert_eq!(sink2.last_end().rich.attachments.len(), 1);
}

#[tokio::test]
async fn a_store_failure_delivers_text_and_the_note_not_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, mut ctx) = setup(&pool, "t-storefail").await;
    // The turn's channel instance does not own the conversation: the store's
    // ownership check refuses, exactly as a real store failure would surface.
    insert_channel(&pool, "chan-other").await;
    ctx.channel_instance = "chan-other".to_string();
    grant_both(&pool, &alice, "chan-other", "capability:rich").await;
    let content = json!([image_block(PNG, "image/png", Some(json!(["user"])))]);
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm,
        capability_with(content.clone(), false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    let end = sink.last_end();
    // Spec §6.1: a store failure is NOT an error end: text + the fixed note, no refs.
    assert!(end.error.is_none(), "must be a success end: {end:?}");
    assert!(end.rich.attachments.is_empty());
    assert_eq!(end.text, "done\n\n[1 attachment(s) could not be delivered]");
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (0, 0));
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message WHERE role = 'assistant' AND content::text LIKE '%done%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(persisted, 1, "history keeps the assistant message");

    // Positive control: with the real instance the identical script delivers.
    let sink2 = Arc::new(RecordingSink::default());
    let llm2 = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps2 = rich_deps(
        pool.clone(),
        llm2,
        capability_with(content, false),
        sink2.clone(),
    );
    run(&deps2, ctx_in(&pool, alice, "t-storefail-ok").await).await;
    assert_eq!(sink2.last_end().rich.attachments.len(), 1);
}

#[tokio::test]
async fn attachments_and_links_never_leak_into_the_next_turn() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-iso").await;
    let sink = Arc::new(RecordingSink::default());
    let mut results = HashMap::new();
    results.insert(
        "show".to_string(),
        CallResult {
            content: json!([
                image_block(PNG, "image/png", Some(json!(["user"]))),
                link("https://example.com/a", "A")
            ]),
            is_error: false, structured_content: None,
        },
    );
    let cap = Arc::new(FakeCapability::new(vec![tool("show")], results));
    // Turn 1 calls the tool; turn 2 (same deps, same conversation) does not.
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
        done(),
    ]));
    let deps = rich_deps(pool.clone(), llm, cap, sink.clone());
    let ctx2 = ctx_in(&pool, alice, "t-iso").await; // same conversation, new turn id
    run(&deps, ctx).await;
    run(&deps, ctx2).await;
    let ends = sink.ends();
    assert_eq!(ends.len(), 2);
    assert_eq!(
        (
            ends[0].rich.attachments.len(),
            ends[0].rich.consulted_links.len()
        ),
        (1, 1),
        "positive control: turn 1 delivered both"
    );
    assert_eq!(
        ends[1].rich,
        OutboundRich::default(),
        "turn 2 carries nothing from turn 1"
    );
}

#[tokio::test]
async fn a_store_failure_through_the_real_sink_has_one_undeliverable_note_and_keeps_links() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, mut ctx) = setup(&pool, "t-storefail-sink").await;
    insert_channel(&pool, "chan-other").await;
    ctx.channel_instance = "chan-other".to_string();
    grant_both(&pool, &alice, "chan-other", "capability:rich").await;
    let content = json!([
        image_block(PNG, "image/png", Some(json!(["user"]))),
        link("https://example.com/a", "A")
    ]);
    let registry = Arc::new(ConnectionRegistry::new());
    let (tx, mut rx) = mpsc::channel(32);
    registry.attach(
        "chan-other".to_string(),
        caps(true, true),
        tx,
        "h".to_string(),
    );
    let sink = Arc::new(RegistryOutboundSink::new(registry));
    sink.bind_turn(&ctx.turn_id.0, "chan-other");
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm,
        capability_with(content, false),
        sink.clone(),
    );
    run(&deps, ctx).await;
    let end = next_outbound_end(&mut rx).expect("an OutboundEnd reached the channel");
    assert!(end.error.is_none());
    assert!(end.attachments.is_empty());
    assert_eq!(end.text, "done\n\n[1 attachment(s) could not be delivered]");
    assert_eq!(
        end.text.matches("attachment(s)").count(),
        1,
        "exactly one note"
    );
    assert_eq!(end.consulted_links.len(), 1, "links still delivered");
    assert_eq!(blob_count(&pool).await, 0);
}

/// A capability whose `isError` is the STRING "true" (not a JSON bool), reached
/// through the real `HttpMcpClient`. The flag must fail closed: the user-audience
/// PNG and link are withheld and the model sees `is_error: true`.
#[tokio::test]
async fn a_capability_returning_a_string_is_error_delivers_nothing_and_the_model_sees_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let server = wiremock::MockServer::start().await;
    let rpc = |method: &str, result: Value| {
        wiremock::Mock::given(wiremock::matchers::body_partial_json(
            json!({ "method": method }),
        ))
        .respond_with(move |req: &wiremock::Request| {
            // Echo the REQUEST'S id: the client rejects a plain JSON answer carrying any other id.
            let id = serde_json::from_slice::<Value>(&req.body)
                .map(|v| v["id"].clone())
                .unwrap_or_default();
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": result.clone()}))
        })
    };
    rpc(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
                             "serverInfo": {"name": "fake", "version": "1"}}),
    )
    .mount(&server)
    .await;
    rpc(
        "tools/list",
        json!({"tools": [{"name": "show", "description": "d", "inputSchema": {"type": "object"}}]}),
    )
    .mount(&server)
    .await;
    rpc(
        "tools/call",
        json!({"content": [
            {"type": "text", "text": "boom"},
            image_block(PNG, "image/png", Some(json!(["user"]))),
            {"type": "resource_link", "uri": "https://example.com/a", "title": "A",
             "annotations": {"audience": ["user"]}},
        ], "isError": "true"}),
    )
    .mount(&server)
    .await;

    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "rich", &server.uri(), &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:rich").await;
    let ctx = turn_ctx(&pool, alice, CHAN, "t-strerr").await;

    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(kubeclaw_coordinator::HttpMcpClient::new(
            Duration::from_secs(5),
        )),
        sink.clone(),
    );
    run(&deps, ctx).await;

    let block = result_block(&llm.requests()[1], "c1");
    assert_eq!(block["is_error"], true, "a non-boolean isError is an error");
    // The error must come from the capability's fail-closed result ("boom"), not from a failed listing
    // ("unknown tool"), which would also be an error with no attachments and so pass vacuously.
    let text = block["content"].to_string();
    assert!(text.contains("boom"), "{text}");
    assert!(!text.contains("unknown tool"), "{text}");
    let end = sink.last_end();
    assert!(end.rich.attachments.is_empty() && end.rich.consulted_links.is_empty());
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (0, 0));
}

/// A provider (or a script) that reuses a `tool_use_id` across turns must not
/// get THIS turn's image attached to an OLDER history row with the same id.
#[tokio::test]
async fn a_reused_tool_use_id_attaches_the_image_only_to_the_current_turns_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-reuse").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),                                   // turn 1
        tool_call("c1", "rich__show", json!({})), // same id again in turn 2
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(png_result(None), false),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    run(&deps, ctx_in(&pool, alice, "t-reuse").await).await;

    let req = &llm.requests()[3]; // turn 2, after its tool call
    let rows: Vec<&Value> = req
        .messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == "c1")
        .collect();
    assert_eq!(rows.len(), 2, "both turns' c1 rows are in history");
    assert_eq!(
        rows[0]["content"], IMAGE_PLACEHOLDER,
        "older row stays a placeholder"
    );
    assert_eq!(
        rows[1]["content"][1]["type"], "kubeclaw_image",
        "this turn's row carries the image"
    );
}

/// An image on an `isError` result is never shown to the model: it gets the
/// placeholder text only.
#[tokio::test]
async fn an_image_on_an_error_result_is_not_sent_to_the_model() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-err-img").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        capability_with(png_result(None), true),
        Arc::new(RecordingSink::default()),
    );
    run(&deps, ctx).await;
    let block = result_block(&llm.requests()[1], "c1");
    assert_eq!(block["is_error"], true);
    assert_eq!(block["content"], IMAGE_PLACEHOLDER);
    assert!(!serde_json::to_string(&llm.requests()[1].messages)
        .unwrap()
        .contains("kubeclaw_image"));
}
#[tokio::test]
async fn a_token_cancelled_turn_stores_nothing_and_ends_once_without_attachments() {
    use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "t-cancel-token").await;
    let sink = Arc::new(RecordingSink::default());
    let reached = Arc::new(tokio::sync::Notify::new());
    let llm = Arc::new(StallLlm {
        calls: Default::default(),
        first: tool_call("c1", "rich__show", json!({})),
        reached: reached.clone(),
    });
    let cap = capability_with(
        json!([image_block(PNG, "image/png", Some(json!(["user"])))]),
        false,
    );
    let deps = Arc::new(rich_deps(pool.clone(), llm, cap.clone(), sink.clone()));
    let key = SlotKey::new(CHAN, "t-cancel-token");
    let who = Owner::new(alice, "");
    let guard = match deps.turn_control.enter(
        key.clone(),
        Admission {
            turn_id: ctx.turn_id.0.clone(),
            owner: who.clone(),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("idle conversation"),
    };
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), Vec::new()).await
    });
    tokio::time::timeout(Duration::from_secs(30), reached.notified())
        .await
        .expect("stalled on the second LLM call");
    assert!(
        deps.turn_control
            .cancel_for_owner(&key, &who, Canceller::Principal(alice))
            .running
    );
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();
    // Positive control: the tool really ran (and produced a user PNG) before the cancel.
    assert!(cap.calls().iter().any(|(_, _, t)| t == "show"));
    let ends = sink.ends();
    assert_eq!(ends.len(), 1, "exactly one End");
    assert_eq!(
        ends[0].code.as_deref(),
        Some(kubeclaw_coordinator::turn::TURN_CANCELLED_CODE)
    );
    assert!(ends[0].rich.attachments.is_empty());
    assert_eq!((blob_count(&pool).await, link_count(&pool).await), (0, 0));
}

#[tokio::test]
async fn a_delivered_resource_file_carries_a_sanitised_name_on_its_outbound_ref() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_alice, ctx) = setup(&pool, "t-name").await;
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "rich__show", json!({})),
        done(),
    ]));
    let block = json!({"type": "resource", "annotations": {"audience": ["user"]},
        "resource": {"uri": "file:///var/../Quarterly Report.pdf", "mimeType": "application/pdf", "blob": b64(b"%PDF-1.7 quarterly")}});
    let deps = rich_deps(pool.clone(), llm, capability_with(json!([block]), false), sink.clone());
    run(&deps, ctx).await;
    let end = sink.last_end();
    assert_eq!(end.rich.attachments.len(), 1);
    assert_eq!(end.rich.attachments[0].name, "Quarterly Report.pdf");
}

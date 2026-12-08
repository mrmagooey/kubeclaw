//! Subagent attachments, task 2 (docs/specs/2026-11-23-v2-subagent-attachments.md A2, A3, A4): what a run's model sees of the
//! attachments passed to it and of the images its inner tools produce.
//!
//! One provider: a run's requests (the subagent system prefix) take the next script, else answer `REPORT`, and are recorded;
//! everything else is the scripted parent. Every refusal test has an accepted twin that differs only in the property under test.

mod common;

use async_trait::async_trait;
use base64::Engine;
use common::{grant_both, insert_background_tool, insert_tool, rich_deps, task_world, tool, turn_ctx, RecordingSink};
use kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::task_tick_and_wait;
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::{run_turn, TurnDeps};
use kubeclaw_coordinator::{CallResult, FakeCapability};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

const START: &str = "kubeclaw/start_agent";
const RUN: &str = "kubeclaw/run_agent";
const WAIT: Duration = Duration::from_secs(30);
const CHAN: &str = "chan-1";
const CONV: &str = "c1";
const MIB: usize = 1024 * 1024;
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

struct Model {
    parent: FakeLlm,
    images: bool,
    docs: bool,
    run_script: Mutex<VecDeque<Vec<StreamEvent>>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
    entered: Notify,
}

#[async_trait]
impl LlmProvider for Model {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            self.run_reqs.lock().unwrap().push(req);
            self.entered.notify_waiters();
            let events = self.run_script.lock().unwrap().pop_front().unwrap_or_else(|| text_turn("REPORT"));
            return Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>())));
        }
        self.parent.complete(req).await
    }
    fn supports_images(&self) -> bool {
        self.images
    }
    fn supports_document(&self, mime: &str) -> bool {
        self.docs && mime == "application/pdf"
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    model: Arc<Model>,
    principal: PrincipalId,
}

#[derive(Clone, Copy)]
struct Opts {
    images: bool,
    docs: bool,
    window: Option<(u32, u32)>,
    one_slot: bool,
}

const OPTS: Opts = Opts { images: true, docs: false, window: None, one_slot: false };

async fn world(parent: Vec<Vec<StreamEvent>>, run_script: Vec<Vec<StreamEvent>>, jobs: FakeJobRunner, o: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    insert_tool(&pool, "http_get").await;
    for r in ["tool:slow", "tool:http_get", "tool:kubeclaw/start_agent", "tool:kubeclaw/run_agent", "tool:kubeclaw/read_attachment", "agent:general"] {
        grant_both(&pool, &t.principal, CHAN, r).await;
    }
    let model = Arc::new(Model {
        parent: FakeLlm::scripted(parent),
        images: o.images,
        docs: o.docs,
        run_script: Mutex::new(run_script.into()),
        run_reqs: Mutex::default(),
        entered: Notify::new(),
    });
    let cap = FakeCapability::new(vec![tool("slow_task")], HashMap::from([("slow_task".to_string(), CallResult { content: json!([]), is_error: false, structured_content: None })]));
    let mut deps = rich_deps(pool.clone(), model.clone(), Arc::new(cap), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(jobs);
    deps.background = Arc::new(BackgroundJobs::new(Default::default()));
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)));
    if o.one_slot {
        deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(AgentRunLimits { max_per_turn: 1, ..AgentRunLimits::default() }));
    }
    if let Some((window, max_out)) = o.window {
        deps.context_window_tokens = window;
        deps.max_output_tokens = max_out;
    }
    W { pool, _g: g, deps: Arc::new(deps), model, principal: t.principal }
}

async fn inbound(w: &W) {
    let ctx = turn_ctx(&w.pool, w.principal, CHAN, CONV).await;
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
}

/// One user message of the conversation carrying every `(sha char, mime, bytes, name)` as a blob and a reference block.
async fn attach(pool: &PgPool, items: &[(char, &str, Vec<u8>, &str)]) {
    let mut blocks = vec![];
    let mut shas = vec![];
    for (c, mime, bytes, name) in items {
        let sha = c.to_string().repeat(64);
        kubeclaw_store::attachment::insert_blob(pool, CHAN, &sha, mime, bytes.len() as i64, bytes).await.unwrap();
        blocks.push(json!({"type": "kubeclaw_attachment", "sha256": sha, "mime": mime, "size": bytes.len(), "name": name}));
        shas.push(sha);
    }
    let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, CHAN, CONV).await.unwrap();
    kubeclaw_store::conversation::append_user_message_with_attachments(pool, conv, &json!(blocks), CHAN, &shas, None).await.unwrap();
}

fn handle(c: char) -> String {
    format!("att_{}", c.to_string().repeat(12))
}

fn call(tool: &'static str, handles: &[String]) -> (&'static str, &'static str, Value) {
    ("r1", tool, json!({"profile": "general", "task": "go", "attachments": handles}))
}

/// The blocks of the first message of the run's FIRST request.
fn first_blocks(w: &W) -> Vec<Value> {
    let req = w.model.run_reqs.lock().unwrap().first().cloned().expect("the run made a request");
    req.messages[0].content.as_array().cloned().unwrap_or_else(|| panic!("the task row is blocks: {:?}", req.messages[0].content))
}

fn count(blocks: &[Value], ty: &str) -> usize {
    blocks.iter().filter(|b| b["type"] == ty).count()
}

fn texts(blocks: &[Value]) -> Vec<String> {
    blocks.iter().filter(|b| b["type"] == "text").map(|b| b["text"].as_str().unwrap().to_string()).collect()
}

/// Completes once the run has made at least one request (an event, not a sleep).
async fn wait_first_run_request(w: &W) {
    tokio::time::timeout(WAIT, async {
        loop {
            let notified = w.model.entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !w.model.run_reqs.lock().unwrap().is_empty() {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("the run made no request");
}

async fn run_status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run").fetch_one(pool).await.unwrap()
}

fn png_of(len: usize, seed: u8) -> Vec<u8> {
    assert_eq!(MAX_ATTACHMENT_BYTES, 5 * MIB, "the fixtures assume the 5 MiB inline size");
    let mut v = PNG.to_vec();
    v.resize(len, seed);
    v
}

#[tokio::test]
async fn passed_image_reaches_the_run_model_when_supported() {
    let h = handle('a');
    let w = world(vec![calls(&[call(RUN, &[h.clone()])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "pic.png")]).await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(texts(&blocks)[0], "go", "the task text leads");
    assert_eq!(count(&blocks, "image"), 1, "{blocks:?}");
    let image = blocks.iter().find(|b| b["type"] == "image").unwrap();
    assert_eq!(image["source"]["data"], base64::engine::general_purpose::STANDARD.encode(PNG));
    assert!(texts(&blocks).iter().any(|t| t.starts_with("[attachment att_aaaaaaaaaaaa: pic.png, image/png, 12 bytes]")));
}

#[tokio::test]
async fn passed_image_is_a_label_when_not_supported() {
    let h = handle('a');
    let o = Opts { images: false, ..OPTS };
    let w = world(vec![calls(&[call(RUN, &[h.clone()])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), o).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "pic.png")]).await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(count(&blocks, "image"), 0, "{blocks:?}");
    assert!(texts(&blocks).iter().any(|t| t == "[attachment att_aaaaaaaaaaaa: pic.png, image/png, 12 bytes]"), "{blocks:?}");
}

#[tokio::test]
async fn passed_document_is_native_when_supported_and_fits() {
    let h = handle('d');
    let o = Opts { docs: true, ..OPTS };
    let w = world(vec![calls(&[call(RUN, &[h.clone()])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), o).await;
    attach(&w.pool, &[('d', "application/pdf", b"%PDF-1.4".to_vec(), "doc.pdf")]).await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(count(&blocks, "kubeclaw_document"), 1, "{blocks:?}");
    assert_eq!(blocks.iter().find(|b| b["type"] == "kubeclaw_document").unwrap()["mime"], "application/pdf");

    // Twin: the provider cannot read the type, so the same document is only its label.
    let w = world(vec![calls(&[call(RUN, &[h.clone()])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(&w.pool, &[('d', "application/pdf", b"%PDF-1.4".to_vec(), "doc.pdf")]).await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(count(&blocks, "kubeclaw_document"), 0, "{blocks:?}");
    assert!(texts(&blocks).iter().any(|t| t.starts_with("[attachment att_dddddddddddd: doc.pdf, application/pdf")));
}

#[tokio::test]
async fn passed_media_share_one_budget() {
    // 5 MiB is exactly the inline size: three of them are 15 MiB against the run's 10 MiB, so the first two load and the third is a label.
    let hs: Vec<String> = ['a', 'b', 'c'].iter().map(|c| handle(*c)).collect();
    let w = world(vec![calls(&[call(RUN, &hs)]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(
        &w.pool,
        &[
            ('a', "image/png", png_of(5 * MIB, 1), "a.png"),
            ('b', "image/png", png_of(5 * MIB, 2), "b.png"),
            ('c', "image/png", png_of(5 * MIB, 3), "c.png"),
        ],
    )
    .await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(count(&blocks, "image"), 2, "two loaded");
    let labels: Vec<String> = texts(&blocks).into_iter().filter(|t| t.starts_with("[attachment ")).collect();
    assert_eq!(labels.len(), 3, "every item keeps its label: {labels:?}");
    let c = blocks.iter().position(|b| b["text"].as_str().is_some_and(|t| t.contains("c.png"))).unwrap();
    assert!(blocks[..c].iter().filter(|b| b["type"] == "image").count() == 2 && !blocks[c..].iter().any(|b| b["type"] == "image"), "the third is the label only");
}

#[tokio::test]
async fn vanished_blob_renders_no_longer_available() {
    let (a, b) = (handle('a'), handle('b'));
    let w = world(vec![calls(&[("s1", START, json!({"profile": "general", "task": "go", "attachments": [a, b]}))]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "gone.png"), ('b', "image/png", PNG.to_vec(), "kept.png")]).await;
    inbound(&w).await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run WHERE mode = 'background'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 1, "the background run was admitted with both attachments");
    // Between admission and execution the first blob goes away.
    sqlx::query("DELETE FROM message_attachment WHERE sha256 = $1").bind("a".repeat(64)).execute(&w.pool).await.unwrap();
    sqlx::query("DELETE FROM blob WHERE sha256 = $1").bind("a".repeat(64)).execute(&w.pool).await.unwrap();
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps)).await.expect("a tick must not hang");
    wait_first_run_request(&w).await;
    let blocks = first_blocks(&w);
    assert!(
        texts(&blocks).iter().any(|t| t == "[attachment att_aaaaaaaaaaaa: gone.png, image/png, 12 bytes] (no longer available)"),
        "{blocks:?}"
    );
    assert_eq!(count(&blocks, "image"), 1, "the surviving image still loads, the run continues");
    assert!(texts(&blocks).iter().any(|t| t == "[attachment att_bbbbbbbbbbbb: kept.png, image/png, 12 bytes]"), "{blocks:?}");
}

fn image_job() -> FakeJobRunner {
    let data = base64::engine::general_purpose::STANDARD.encode(PNG);
    FakeJobRunner::new(HashMap::from([(
        "http_get".to_string(),
        JobResult::Ok(json!({"content": [{"type": "image", "data": data, "mimeType": "image/png"}], "isError": false})),
    )]))
}

#[tokio::test]
async fn inner_tool_image_reaches_the_run_model() {
    let run_script = vec![calls(&[("t1", "http_get", json!({}))]), text_turn("done")];
    let w = world(vec![calls(&[call(RUN, &[])]), text_turn("ok")], run_script, image_job(), OPTS).await;
    inbound(&w).await;
    let reqs = w.model.run_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "tool call then report");
    let wire = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(wire.contains("kubeclaw_image") && wire.contains(&base64::engine::general_purpose::STANDARD.encode(PNG)), "{wire}");

    // Twin: a model path without images gets only the placeholder.
    let run_script = vec![calls(&[("t1", "http_get", json!({}))]), text_turn("done")];
    let w = world(vec![calls(&[call(RUN, &[])]), text_turn("ok")], run_script, image_job(), Opts { images: false, ..OPTS }).await;
    inbound(&w).await;
    let reqs = w.model.run_reqs.lock().unwrap().clone();
    let wire = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(!wire.contains("kubeclaw_image") && !wire.contains(&base64::engine::general_purpose::STANDARD.encode(PNG)), "{wire}");
}

#[tokio::test]
async fn run_estimate_counts_media() {
    // A window whose limit (3/4 of it, less the output allowance) holds the text-only run but not one image (1600 tokens).
    let o = Opts { window: Some((3_000, 1_000)), ..OPTS };
    let h = handle('a');
    let w = world(vec![calls(&[call(RUN, &[])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), o).await;
    inbound(&w).await;
    assert_eq!(run_status(&w.pool).await, "completed", "positive control: no media fits");

    let w = world(vec![calls(&[call(RUN, &[h])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), o).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "pic.png")]).await;
    inbound(&w).await;
    assert_eq!(run_status(&w.pool).await, "context_exhausted", "the estimate counted the image");
    let sent_image = w.model.run_reqs.lock().unwrap().iter().any(|r| serde_json::to_string(&r.messages).unwrap().contains("\"image\""));
    assert!(!sent_image, "no model call carried the image");
}

/// Background-admits a run passing `a` (gone.png) and `b` (kept.png), lets `between` change the world, then ticks and returns the run's
/// first task row.
async fn background_after(between: impl AsyncFnOnce(&PgPool)) -> Vec<Value> {
    let (a, b) = (handle('a'), handle('b'));
    let w = world(vec![calls(&[("s1", START, json!({"profile": "general", "task": "go", "attachments": [a, b]}))]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "gone.png"), ('b', "image/png", PNG.to_vec(), "kept.png")]).await;
    inbound(&w).await;
    between(&w.pool).await;
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps)).await.expect("a tick must not hang");
    wait_first_run_request(&w).await;
    first_blocks(&w)
}

#[tokio::test]
async fn blob_owned_by_another_instance_renders_no_longer_available() {
    let blocks = background_after(async |pool| {
        // After admission the message's binding moves to ANOTHER channel instance (same sha, same bytes); this instance has no such blob.
        let sha = "a".repeat(64);
        kubeclaw_store::attachment::insert_blob(pool, "chan-other", &sha, "image/png", PNG.len() as i64, PNG).await.unwrap();
        sqlx::query("UPDATE message_attachment SET channel_instance_id = 'chan-other' WHERE sha256 = $1").bind(&sha).execute(pool).await.unwrap();
        sqlx::query("DELETE FROM blob WHERE channel_instance_id = $1 AND sha256 = $2").bind(CHAN).bind(&sha).execute(pool).await.unwrap();
    })
    .await;
    assert!(
        texts(&blocks).iter().any(|t| t == "[attachment att_aaaaaaaaaaaa: gone.png, image/png, 12 bytes] (no longer available)"),
        "{blocks:?}"
    );
    assert_eq!(count(&blocks, "image"), 1, "only the owned image loads: {blocks:?}");
    assert!(texts(&blocks).iter().any(|t| t == "[attachment att_bbbbbbbbbbbb: kept.png, image/png, 12 bytes]"), "{blocks:?}");
}

#[tokio::test]
async fn large_blob_stays_a_label_and_is_never_loaded() {
    let h = handle('a');
    let big = png_of(6 * MIB, 7);
    let w = world(vec![calls(&[call(RUN, &[h.clone()])]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), OPTS).await;
    attach(&w.pool, &[('a', "image/png", big.clone(), "big.png")]).await;
    inbound(&w).await;
    let blocks = first_blocks(&w);
    assert_eq!(count(&blocks, "image"), 0, "{blocks:?}");
    assert_eq!(count(&blocks, "kubeclaw_document"), 0, "{blocks:?}");
    assert!(texts(&blocks).iter().any(|t| t == &format!("[attachment att_aaaaaaaaaaaa: big.png, image/png, {} bytes]", big.len())), "{blocks:?}");
    let wire = serde_json::to_string(&w.model.run_reqs.lock().unwrap().iter().map(|r| r.messages.clone()).collect::<Vec<_>>()).unwrap();
    assert!(!wire.contains("\"image\""), "no request carried an image");
    assert_eq!(run_status(&w.pool).await, "completed");
}

/// The run's second request, after one inner `http_get` image, as wire text; the first block row is the task row.
async fn inner_image_after_passed(sizes: &[usize], inner_expected: bool) {
    let chars = ['a', 'b', 'c'];
    let hs: Vec<String> = chars[..sizes.len()].iter().map(|c| handle(*c)).collect();
    let run_script = vec![calls(&[("t1", "http_get", json!({}))]), text_turn("done")];
    let w = world(vec![calls(&[call(RUN, &hs)]), text_turn("ok")], run_script, image_job(), OPTS).await;
    let items: Vec<(char, &str, Vec<u8>, &str)> = sizes.iter().enumerate().map(|(i, n)| (chars[i], "image/png", png_of(*n, i as u8 + 1), "p.png")).collect();
    attach(&w.pool, &items).await;
    inbound(&w).await;
    let reqs = w.model.run_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "tool call then report");
    let first = reqs[1].messages[0].content.as_array().unwrap().clone();
    assert_eq!(count(&first, "image"), sizes.len(), "every passed image loaded: {first:?}");
    let wire = serde_json::to_string(&reqs[1].messages[1..]).unwrap();
    assert_eq!(wire.contains("kubeclaw_image"), inner_expected, "inner image reach: {wire}");
}

#[tokio::test]
async fn passed_media_and_inner_tool_images_share_the_counter() {
    // Two 5 MiB passed images fill the run's 10 MiB: the inner tool's image no longer fits and stays the placeholder.
    inner_image_after_passed(&[5 * MIB, 5 * MIB], false).await;
    // Twin: one 5 MiB passed image leaves room, so the inner image reaches the model.
    inner_image_after_passed(&[5 * MIB], true).await;
}

/// Removes `tool:kubeclaw/read_attachment` from one side of the effective grant (`user` = the principal, `channel_instance` = the ceiling).
async fn revoke_read(pool: &PgPool, subject_kind: &str) {
    sqlx::query(
        "DELETE FROM role_permission WHERE resource = 'tool:kubeclaw/read_attachment' \
         AND role_id IN (SELECT role_id FROM role_binding WHERE subject_kind = $1)",
    )
    .bind(subject_kind)
    .execute(pool)
    .await
    .unwrap();
}

/// One turn: a call passing `a` (refused when the grant is gone) and then a plain call. With ONE slot per turn, the plain call only runs when the
/// refused one spent no slot.
async fn deny_case(revoke: Option<&str>) -> (String, W) {
    let h = handle('a');
    let o = Opts { one_slot: true, ..OPTS };
    let plain = ("r2", RUN, json!({"profile": "general", "task": "plain"}));
    let w = world(vec![calls(&[call(RUN, &[h]), plain]), text_turn("ok")], vec![], FakeJobRunner::new(HashMap::new()), o).await;
    attach(&w.pool, &[('a', "image/png", PNG.to_vec(), "pic.png")]).await;
    if let Some(kind) = revoke {
        revoke_read(&w.pool, kind).await;
    }
    inbound(&w).await;
    let req = w.model.parent.requests().last().cloned().expect("a parent request");
    let seen = req.messages.iter().flat_map(|m| m.content.as_array().cloned().unwrap_or_default()).filter(|b| b["tool_use_id"] == "r1").map(|b| b.to_string()).collect::<Vec<_>>().join("");
    (seen, w)
}

#[tokio::test]
async fn passing_attachments_needs_the_read_attachment_grant() {
    for kind in ["user", "channel_instance"] {
        let (seen, w) = deny_case(Some(kind)).await;
        assert!(seen.contains("attachment not available"), "{kind}: {seen}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
        assert_eq!(rows, 1, "{kind}: no run row for the refused call; only the plain follow-up (so its slot was still free)");
        let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'tool:kubeclaw/read_attachment' AND verdict = 'deny'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert!(denied >= 1, "{kind}: the deny is audited");
    }
}

#[tokio::test]
async fn passing_attachments_with_the_read_attachment_grant_is_accepted() {
    let (seen, w) = deny_case(None).await;
    assert!(!seen.contains("attachment not available"), "{seen}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 1, "the call with attachments took the one slot; the plain one was turn-limited");
    assert!(!w.model.run_reqs.lock().unwrap().is_empty(), "the run started");
}

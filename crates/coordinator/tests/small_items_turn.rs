//! The small interface items (docs/specs/2026-10-29-v2-small-interface-items.md) through a real `run_turn`: real Postgres, `FakeLlm`,
//! `FakeCapability`. Sections, added by later tasks: B output limit and truncation, A hook citations, D consume flag, C large
//! by-handle items. The harness below is shared by all of them.
#![allow(dead_code)] // sections added by later tasks use different parts of the harness
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use common::{grant_both, insert_channel, insert_user, rich_deps, seed_capability, turn_ctx};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::{run_turn, OutboundRich, OutboundSink, TurnDeps};
use kubeclaw_coordinator::{CallResult, CapabilityClient, FakeCapability, McpTool, RouteOutcome};
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

pub const CHAN: &str = "chan-1";
pub const PRE: &str = "kubeclaw.on_turn_pre";
pub const REPLY: &str = "kubeclaw.on_turn_reply";
pub const POST: &str = "kubeclaw.on_turn_post";
pub const ATT: &str = "kubeclaw.on_attachment";
pub const MARKER: &str = "\n\n[reply cut off: output limit reached]";

/// Records every chunk and every terminal End (text, error, rich output).
#[derive(Default)]
pub struct ChunkSink {
    chunks: Mutex<Vec<String>>,
    ends: Mutex<Vec<(String, Option<String>, OutboundRich)>>,
}
impl ChunkSink {
    pub fn chunks(&self) -> Vec<String> {
        self.chunks.lock().unwrap().clone()
    }
    /// `(text, error, rich)` of the last End.
    pub fn last_end(&self) -> (String, Option<String>, OutboundRich) {
        self.ends.lock().unwrap().last().cloned().expect("the turn never reached send_end")
    }
}
#[async_trait::async_trait]
impl OutboundSink for ChunkSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, d: &str) -> anyhow::Result<()> {
        self.chunks.lock().unwrap().push(d.to_string());
        Ok(())
    }
    async fn send_end(&self, _turn_id: &str, text: &str, error: Option<String>, rich: OutboundRich) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push((text.to_string(), error, rich));
        Ok(RouteOutcome::Delivered)
    }
}

/// A capability seeded and granted to alice on `chan-1`.
pub struct CapSpec {
    pub name: &'static str,
    pub hooks: &'static [&'static str],
    /// The manifest `hook_config` column (`json!({})` for none).
    pub hook_config: Value,
    /// The manifest `uses` column; `Value::Null` leaves the column default.
    pub uses: Value,
}
pub fn spec(name: &'static str, hooks: &'static [&'static str], hook_config: Value) -> CapSpec {
    CapSpec { name, hooks, hook_config, uses: Value::Null }
}

pub struct W {
    pub pool: PgPool,
    pub _g: Option<kubeclaw_test_support::Guard>,
    pub alice: PrincipalId,
    pub sink: Arc<ChunkSink>,
    pub cap: Arc<FakeCapability>,
    pub llm: Arc<FakeLlm>,
    pub deps: Arc<TurnDeps>,
}

pub fn ep(name: &str) -> String {
    format!("http://{name}.test/mcp")
}
pub fn ok(content: Value) -> CallResult {
    CallResult { content, is_error: false, structured_content: None }
}
pub fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
pub fn say_text(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.into()), StreamEvent::End { stop_reason: "end_turn".into() }]
}
pub fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}
/// Capability `mail` (tool `peek`) is always registered by `world`; this is its canned answer.
pub fn mail_cap() -> FakeCapability {
    FakeCapability::new(vec![peek_tool()], HashMap::from([("peek".to_string(), ok(text("peeked")))]))
}

/// alice on `chan-1` with capability `mail` plus `caps`; `tweak` edits the `TurnDeps` before it is shared.
pub async fn world(llm: FakeLlm, caps: &[CapSpec], cap: FakeCapability, tweak: impl FnOnce(&mut TurnDeps)) -> W {
    world_with(llm, caps, Arc::new(cap), None, tweak).await
}

/// `world`, with the capability client the turn uses supplied (a wrapper around `cap`, or `None` for `cap` itself).
pub async fn world_with(
    llm: FakeLlm,
    caps: &[CapSpec],
    cap: Arc<FakeCapability>,
    client: Option<Arc<dyn CapabilityClient>>,
    tweak: impl FnOnce(&mut TurnDeps),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "mail", &ep("mail"), &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    for s in caps {
        seed_capability(&pool, s.name, &ep(s.name), s.hooks).await;
        sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
            .bind(s.name)
            .bind(&s.hook_config)
            .execute(&pool)
            .await
            .unwrap();
        if !s.uses.is_null() {
            sqlx::query("UPDATE capability_manifest SET uses = $2 WHERE name = $1")
                .bind(s.name)
                .bind(&s.uses)
                .execute(&pool)
                .await
                .unwrap();
        }
        grant_both(&pool, &alice, CHAN, &format!("capability:{}", s.name)).await;
    }
    let sink = Arc::new(ChunkSink::default());
    let llm = Arc::new(llm);
    let client: Arc<dyn CapabilityClient> = client.unwrap_or_else(|| cap.clone());
    let mut d = rich_deps(pool.clone(), llm.clone(), client, sink.clone());
    tweak(&mut d);
    W { pool, _g: Some(g), alice, sink, cap, llm, deps: Arc::new(d) }
}

/// A world over the SAME database, user, channel and capability client as `w`, with a new LLM script and the `TurnDeps` tweaks that
/// matter to a second turn (builtins, jobs). For a later turn of one conversation.
pub fn world_reusing(w: &W, script: Vec<Vec<StreamEvent>>) -> W {
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(w.pool.clone(), llm.clone(), w.deps.capabilities.clone(), w.sink.clone());
    d.builtins = w.deps.builtins.clone();
    d.jobs = w.deps.jobs.clone();
    W { pool: w.pool.clone(), _g: None, alice: w.alice, sink: w.sink.clone(), cap: w.cap.clone(), llm, deps: Arc::new(d) }
}

/// Polls `f` every 10 ms (30 s hang guard) instead of sleeping a fixed time.
pub async fn wait_until(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !f() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hang guard: the awaited state never arrived");
}

/// One inbound turn in conversation `conv` (turn id `turn`).
pub async fn say(w: &W, conv: &str, turn: &str, msg: &str) -> anyhow::Result<RouteOutcome> {
    say_with(w, conv, turn, msg, Vec::new()).await
}
pub async fn say_with(w: &W, conv: &str, turn: &str, msg: &str, attachments: Vec<AttachmentRef>) -> anyhow::Result<RouteOutcome> {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.turn_id = TurnId(turn.to_string());
    ctx.native_identity = Some("alice-native".to_string());
    run_turn(&w.deps, ctx, Some(msg.to_string()), attachments).await
}

/// The persisted rows of `role` (`"user"`, `"assistant"`, `"tool"`) as JSON text, oldest first.
pub async fn rows(w: &W, role: &str) -> Vec<String> {
    sqlx::query_scalar(&format!("SELECT content::text FROM message WHERE role = '{role}' ORDER BY id"))
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

/// The arguments every call to `endpoint` received, in call order.
pub fn args_to(w: &W, endpoint: &str) -> Vec<Value> {
    w.cap.arguments().into_iter().filter(|(e, _)| e == endpoint).map(|(_, a)| a).collect()
}

// ======================================================================= B: output limit

#[tokio::test]
async fn the_turn_request_carries_the_configured_output_limit_and_the_default_is_4096() {
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[], mail_cap(), |d| d.max_output_tokens = 777).await;
    say(&w, "c1", "t-1", "hello").await.unwrap();
    assert_eq!(w.llm.requests()[0].max_tokens, 777);
    // control: untouched deps carry the default, so the 777 above is the knob and not a coincidence
    let d = world(FakeLlm::scripted(vec![say_text("ok")]), &[], mail_cap(), |_| {}).await;
    say(&d, "c1", "t-1", "hello").await.unwrap();
    assert_eq!(d.llm.requests()[0].max_tokens, 4096);
}

fn cut(events: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = events;
    v.push(StreamEvent::End { stop_reason: "max_tokens".into() });
    v
}
fn call_peek(id: &str) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: "mail__peek".into(), arguments: json!({}) }
}
fn tool_use_end() -> StreamEvent {
    StreamEvent::End { stop_reason: "tool_use".into() }
}

#[tokio::test]
async fn a_text_reply_cut_at_the_limit_ends_with_the_marker_in_the_chunks_the_end_and_the_stored_row() {
    let w = world(FakeLlm::scripted(vec![cut(vec![StreamEvent::TextDelta("partial".into())])]), &[], mail_cap(), |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.chunks(), vec!["partial".to_string(), MARKER.to_string()], "the marker is ONE more chunk after the model text");
    let (text, error, _) = w.sink.last_end();
    assert_eq!((text.as_str(), error), (format!("partial{MARKER}").as_str(), None));
    let a = rows(&w, "assistant").await;
    assert_eq!(a.len(), 1);
    let stored: Value = serde_json::from_str(&a[0]).unwrap();
    assert_eq!(stored, json!([{"type": "text", "text": format!("partial{MARKER}")}]), "stored once, with the marker");
}

#[tokio::test]
async fn a_cut_reply_with_no_text_is_the_marker_verbatim_and_other_stop_reasons_get_none() {
    let w = world(FakeLlm::scripted(vec![vec![StreamEvent::End { stop_reason: "max_tokens".into() }]]), &[], mail_cap(), |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.last_end().0, MARKER, "leading blank lines included");
    // controls: end_turn and a near-miss spelling carry no marker
    for reason in ["end_turn", "MAX_TOKENS"] {
        let w = world(
            FakeLlm::scripted(vec![vec![StreamEvent::TextDelta("whole".into()), StreamEvent::End { stop_reason: reason.into() }]]),
            &[],
            mail_cap(),
            |_| {},
        )
        .await;
        say(&w, "c1", "t-1", "go").await.unwrap();
        assert_eq!(w.sink.last_end().0, "whole", "{reason}");
    }
}

#[tokio::test]
async fn every_tool_call_of_a_cut_response_is_dropped_and_no_orphan_tool_use_reaches_history() {
    // text, a COMPLETE tool call (its JSON parsed fine), then max_tokens: the call must NOT run and must not be stored
    let script = vec![
        cut(vec![StreamEvent::TextDelta("let me look".into()), call_peek("c1")]),
        vec![StreamEvent::TextDelta("next".into()), StreamEvent::End { stop_reason: "end_turn".into() }],
    ];
    let w = world(FakeLlm::scripted(script), &[], mail_cap(), |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(args_to(&w, &ep("mail")).is_empty(), "the cut call was never executed");
    assert_eq!(w.sink.last_end().0, format!("let me look{MARKER}"), "the turn ended after this response");
    let a = rows(&w, "assistant").await;
    assert_eq!(a.len(), 1);
    assert!(!a[0].contains("tool_use"), "no tool_use block in the stored row: {}", a[0]);
    assert!(rows(&w, "tool").await.is_empty());
    // the next turn's request is valid at the provider: no tool_use anywhere in the history it sends
    say(&w, "c1", "t-2", "again").await.unwrap();
    let wire = serde_json::to_string(&w.llm.requests()[1].messages).unwrap();
    assert!(!wire.contains("tool_use"), "{wire}");
    assert!(wire.contains("reply cut off"), "the marker is in history and replays to the model (documented): {wire}");
    // positive control: an uncut response with the same call DOES run the tool
    let c = world(FakeLlm::scripted(vec![vec![call_peek("c1"), tool_use_end()], say_text("done")]), &[], mail_cap(), |_| {}).await;
    say(&c, "c1", "t-1", "go").await.unwrap();
    assert_eq!(args_to(&c, &ep("mail")).len(), 1, "the control proves the probe can see a call");
}

#[tokio::test]
async fn a_cut_on_the_second_iteration_runs_the_first_iterations_tool_and_ends_with_the_marker_once() {
    let script = vec![
        vec![StreamEvent::TextDelta("looking. ".into()), call_peek("c1"), tool_use_end()],
        cut(vec![StreamEvent::TextDelta("then".into()), call_peek("c2")]),
    ];
    let w = world(FakeLlm::scripted(script), &[], mail_cap(), |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(args_to(&w, &ep("mail")).len(), 1, "iteration 1's tool ran, iteration 2's cut call did not");
    let text = w.sink.last_end().0;
    assert_eq!(text, format!("looking. then{MARKER}"));
    assert_eq!(text.matches("reply cut off").count(), 1, "once, on the cut response only");
    let a = rows(&w, "assistant").await;
    assert_eq!(a.len(), 2);
    assert!(a[0].contains("tool_use") && !a[1].contains("tool_use"), "{a:?}");
}

#[tokio::test]
async fn a_cut_reply_on_a_covered_turn_carries_the_marker_into_the_guard_and_the_verdicts_follow_as_before() {
    let guard = || spec("ga", &[REPLY], json!({REPLY: {}}));
    let cut_script = || vec![cut(vec![StreamEvent::TextDelta("partial".into())])];
    // Pass: the hook's `reply` argument ends with the marker and the user gets it
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(FakeLlm::scripted(cut_script()), &[guard()], cap, |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(w.sink.chunks().is_empty(), "a covered turn streams nothing, not even the marker");
    assert_eq!(args_to(&w, &ep("ga"))[0]["reply"], format!("partial{MARKER}"));
    assert_eq!(w.sink.last_end().0, format!("partial{MARKER}"));
    // Replace: the replacement text is delivered and neither the original nor the marker survives
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(text("[safe]")), Some(json!({"kubeclaw/verdict": "replace"})));
    let w = world(FakeLlm::scripted(cut_script()), &[guard()], cap, |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let delivered = w.sink.last_end().0;
    assert_eq!(delivered, "[safe]");
    assert!(!rows(&w, "assistant").await.join("").contains("reply cut off"));
    // Deny: the denial text, again without the marker
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), Some(json!({"kubeclaw/verdict": "deny"})));
    let w = world(FakeLlm::scripted(cut_script()), &[guard()], cap, |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.last_end().0, "ga: reply declined");
    assert!(!rows(&w, "assistant").await.join("").contains("reply cut off"), "the denied original, marker included, is not stored");
}

#[tokio::test]
async fn an_opted_in_post_hook_sees_the_cut_reply_with_the_marker_on_an_uncovered_turn() {
    let cap = mail_cap().with_endpoint_answer(&ep("pa"), POST, ok(json!([])), None);
    let w = world(
        FakeLlm::scripted(vec![cut(vec![StreamEvent::TextDelta("partial".into())])]),
        &[spec("pa", &[POST], json!({POST: {"include_text": true}}))],
        cap,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    wait_until(|| !args_to(&w, &ep("pa")).is_empty()).await;
    assert_eq!(args_to(&w, &ep("pa"))[0]["reply"], format!("partial{MARKER}"), "the post hook's reply is the delivered text, marker included");
}

#[tokio::test]
async fn a_cut_response_with_a_tool_call_on_a_covered_turn_drops_the_call_and_the_guard_judges_text_plus_marker() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let script = vec![cut(vec![StreamEvent::TextDelta("looking".into()), call_peek("c1")])];
    let w = world(FakeLlm::scripted(script), &[spec("ga", &[REPLY], json!({REPLY: {}}))], cap, |_| {}).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(args_to(&w, &ep("mail")).is_empty(), "the cut call never ran, on a covered turn either");
    assert_eq!(args_to(&w, &ep("ga"))[0]["reply"], format!("looking{MARKER}"), "the guard saw the text WITH the marker");
    let a = rows(&w, "assistant").await.join("");
    assert!(!a.contains("tool_use"), "the covered path's stored rows carry no tool_use either: {a}");
    assert_eq!(w.sink.last_end().0, format!("looking{MARKER}"));
}

// ======================================================================= A: hook citations

pub fn sha_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}
/// Stores `bytes` as a blob owned by `CHAN` and returns the inbound reference to it.
pub async fn store_blob(w: &W, mime: &str, bytes: &[u8]) -> AttachmentRef {
    store_blob_named(w, mime, bytes, "").await
}
pub async fn store_blob_named(w: &W, mime: &str, bytes: &[u8], name: &str) -> AttachmentRef {
    let sha = sha_hex(bytes);
    kubeclaw_store::attachment::insert_blob(&w.pool, CHAN, &sha, mime, bytes.len() as i64, bytes).await.unwrap();
    AttachmentRef { uri: format!("blob:sha256:{sha}"), name: name.to_string(), mime: mime.to_string(), size: bytes.len() as u64, sha256: sha }
}
/// True when any message of the request carries an `image` content block.
pub fn has_image_block(req: &kubeclaw_coordinator::llm::CompletionRequest) -> bool {
    req.messages.iter().any(|m| m.content.as_array().is_some_and(|bs| bs.iter().any(|b| b["type"] == "image")))
}

fn link_block(uri: &str, title: &str) -> Value {
    json!({"type": "resource_link", "uri": uri, "title": title})
}
fn model_text(req: &kubeclaw_coordinator::llm::CompletionRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}
fn uris(rich: &OutboundRich) -> Vec<String> {
    rich.consulted_links.iter().map(|l| l.uri.clone()).collect()
}

#[tokio::test]
async fn an_on_turn_pre_link_reaches_the_end_frame_and_the_model_sees_link_text_not_a_raw_block() {
    let cap = mail_cap().with_endpoint_answer(
        &ep("pre"),
        PRE,
        ok(json!([{"type": "text", "text": "Policy HR-12 applies."}, link_block("https://wiki.example.com/hr-12", "HR-12")])),
        None,
    );
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("pre", &[PRE], json!({}))], cap, |_| {}).await;
    say(&w, "c1", "t-1", "hi").await.unwrap();
    let (_, error, rich) = w.sink.last_end();
    assert!(error.is_none());
    assert_eq!(rich.consulted_links.len(), 1);
    assert_eq!(rich.consulted_links[0].uri, "https://wiki.example.com/hr-12");
    assert_eq!(rich.consulted_links[0].title, "HR-12");
    let wire = model_text(&w.llm.requests()[0]);
    assert!(wire.contains("[link: https://wiki.example.com/hr-12]") && wire.contains("Policy HR-12 applies."), "{wire}");
    assert!(!wire.contains("resource_link"), "no raw MCP block reaches the model: {wire}");
    // injected context is never persisted: no stored row of any role mentions the hook link, so no later turn can replay it from history
    for role in ["user", "assistant", "tool"] {
        let stored = rows(&w, role).await.join("");
        assert!(!stored.contains("hr-12") && !stored.contains("resource_link"), "{role}: {stored}");
    }
}

#[tokio::test]
async fn hook_links_go_before_tool_links() {
    let cap = mail_cap()
        .with_endpoint_answer(&ep("pre"), PRE, ok(json!([link_block("https://hook.example.com/a", "hook")])), None)
        .with_endpoint_answer(&ep("mail"), "peek", ok(json!([{"type": "text", "text": "peeked"}, link_block("https://tool.example.com/b", "tool")])), None);
    let w = world(
        FakeLlm::scripted(vec![vec![call_peek("c1"), tool_use_end()], say_text("done")]),
        &[spec("pre", &[PRE], json!({}))],
        cap,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "hi").await.unwrap();
    assert_eq!(uris(&w.sink.last_end().2), ["https://hook.example.com/a", "https://tool.example.com/b"]);
}

#[tokio::test]
async fn a_guard_denial_after_on_attachment_delivers_no_links_and_the_allow_control_delivers_them() {
    // The same setup twice: on_attachment answers a link, then an on_turn_pre guard answers `verdict`.
    async fn run(verdict: &str) -> W {
        let cap = mail_cap()
            .with_endpoint_answer(&ep("att"), ATT, ok(json!([link_block("https://hook.example.com/att", "att")])), None)
            .with_endpoint_answer(&ep("gate"), PRE, ok(json!([])), Some(json!({"kubeclaw/verdict": verdict})));
        let w = world(
            FakeLlm::scripted(vec![say_text("ok")]),
            &[spec("att", &[ATT], json!({})), spec("gate", &[PRE], json!({}))],
            cap,
            |_| {},
        )
        .await;
        let a = store_blob(&w, "image/png", b"abc").await;
        let _ = say_with(&w, "c1", "t-1", "hi", vec![a]).await;
        w
    }
    // control: with an allow verdict the on_attachment link is delivered, so the probe can see a link reach the sink
    let w = run("allow").await;
    assert_eq!(uris(&w.sink.last_end().2), ["https://hook.example.com/att"]);
    // denial: the on_attachment hook DID run (its endpoint was called) yet no link reached any End and the model was never asked
    let w = run("deny").await;
    assert!(!args_to(&w, &ep("att")).is_empty(), "on_attachment ran before the denial");
    assert!(!args_to(&w, &ep("gate")).is_empty(), "the guard ran");
    let ends = w.sink.ends.lock().unwrap().clone();
    assert!(ends.iter().all(|(_, _, rich)| rich.consulted_links.is_empty()), "a denied turn delivers no hook link: {ends:?}");
    assert!(w.llm.requests().is_empty(), "the denial ended the turn before the model");
}

#[tokio::test]
async fn an_on_attachment_link_reaches_the_end_frame_and_a_link_only_result_does_not_cover_audio() {
    let att_cap = || mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([link_block("https://hook.example.com/att", "att")])), None);
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({}))], att_cap(), |_| {}).await;
    let img = store_blob(&w, "image/png", b"abc").await;
    say_with(&w, "c1", "t-1", "look", vec![img]).await.unwrap();
    assert_eq!(w.sink.last_end().2.consulted_links.len(), 1);
    assert!(model_text(&w.llm.requests()[0]).contains("[link: https://hook.example.com/att]"));
    // the same hook on audio: the link-only result is NOT text coverage, the turn still fails closed
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({}))], att_cap(), |_| {}).await;
    let wav = store_blob(&w, "audio/wav", b"RIFFxxxxWAVE").await;
    let _ = say_with(&w, "c1", "t-1", "listen", vec![wav]).await;
    assert!(!args_to(&w, &ep("att")).is_empty(), "the hook ran (control: the probe sees the call)");
    assert!(w.llm.requests().is_empty(), "uncovered audio never reaches the model");
    let ends = w.sink.ends.lock().unwrap().clone();
    assert!(ends.iter().all(|(_, _, rich)| rich.consulted_links.is_empty()), "{ends:?}");
}

#[tokio::test]
async fn the_real_registry_sink_gates_hook_links_on_the_declared_feature_and_a_reply_guard_replace_drops_them() {
    use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
    use kubeclaw_proto::channel::{coordinator_msg::Payload, Features};
    // channel gating: the registry sink clears the links unless the channel declared the feature (control: it did, in the second run)
    for (declared, want) in [(false, 0usize), (true, 1usize)] {
        let cap = mail_cap().with_endpoint_answer(&ep("pre"), PRE, ok(json!([link_block("https://hook.example.com/a", "a")])), None);
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        registry.attach(CHAN.to_string(), Features { streaming: true, consulted_links: declared, ..Default::default() }, tx, "h".to_string());
        let sink = Arc::new(RegistryOutboundSink::new(registry));
        sink.bind_turn("t-1", CHAN);
        let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("pre", &[PRE], json!({}))], cap, move |d| d.outbound = sink).await;
        say(&w, "c1", "t-1", "hi").await.unwrap();
        let mut end = None;
        while let Ok(msg) = rx.try_recv() {
            if let Some(Payload::OutboundEnd(e)) = msg.unwrap().payload {
                end = Some(e);
            }
        }
        let end = end.expect("an OutboundEnd reached the channel");
        assert_eq!(end.consulted_links.len(), want, "declared={declared}");
    }
    // a reply guard `replace` drops the rich output (links included)
    let cap = mail_cap()
        .with_endpoint_answer(&ep("pre"), PRE, ok(json!([link_block("https://hook.example.com/a", "a")])), None)
        .with_endpoint_answer(&ep("ga"), REPLY, ok(text("[safe]")), Some(json!({"kubeclaw/verdict": "replace"})));
    let w = world(
        FakeLlm::scripted(vec![say_text("ok")]),
        &[spec("pre", &[PRE], json!({})), spec("ga", &[REPLY], json!({REPLY: {}}))],
        cap,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "hi").await.unwrap();
    let (delivered, _, rich) = w.sink.last_end();
    assert_eq!(delivered, "[safe]");
    assert!(rich.consulted_links.is_empty(), "the guard judged text only; links are dropped with the staged attachments");
}

// ======================================================================= D: consume flag

fn consumed() -> Option<Value> {
    Some(json!({"kubeclaw/consumed": true}))
}
fn label_in(req: &kubeclaw_coordinator::llm::CompletionRequest) -> bool {
    model_text(req).contains("[attachment att_")
}
fn image_blocks(req: &kubeclaw_coordinator::llm::CompletionRequest) -> usize {
    req.messages.iter().filter_map(|m| m.content.as_array()).flatten().filter(|b| b["type"] == "image").count()
}

#[tokio::test]
async fn a_consumed_image_is_not_inlined_but_its_label_arrives_and_a_non_consuming_hook_leaves_it_inline() {
    let make = |meta: Option<Value>| mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), meta);
    for (meta, inline) in [(consumed(), false), (None, true), (Some(json!({"kubeclaw/consumed": "true"})), true), (Some(json!({"kubeclaw/consumed": false})), true)] {
        let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({}))], make(meta.clone()), |_| {}).await;
        let a = store_blob_named(&w, "image/png", b"\x89PNG\r\n\x1a\n-img-", "photo.png").await;
        say_with(&w, "c1", "t-1", "look", vec![a]).await.unwrap();
        let req = &w.llm.requests()[0];
        assert_eq!(has_image_block(req), inline, "{meta:?}");
        assert!(label_in(req), "the label and handle always arrive: {meta:?}");
    }
}

#[tokio::test]
async fn consume_with_text_injects_the_text_and_suppresses_the_media_and_is_error_consume_still_fails() {
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(text("a red square")), consumed());
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({}))], cap, |_| {}).await;
    let a = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-img-").await;
    say_with(&w, "c1", "t-1", "look", vec![a]).await.unwrap();
    let req = &w.llm.requests()[0];
    assert!(model_text(req).contains("a red square") && !has_image_block(req));
    // isError + consumed: the hook is fail-closed, the turn fails, nothing reaches the model
    let failing = CallResult { content: json!([]), is_error: true, structured_content: None };
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, failing, consumed());
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[spec("att", &[ATT], json!({}))], cap, |_| {}).await;
    let a = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-img-").await;
    say_with(&w, "c1", "t-1", "look", vec![a]).await.unwrap();
    assert!(!args_to(&w, &ep("att")).is_empty(), "the hook ran (control: the probe sees the call)");
    assert!(w.sink.last_end().1.is_some() && w.llm.requests().is_empty());
}

#[tokio::test]
async fn uncovered_audio_fails_unless_the_receiving_hook_consumed_it() {
    for (meta, fails) in [(None, true), (consumed(), false), (Some(json!({"kubeclaw/consumed": 1})), true)] {
        let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), meta.clone());
        let w = world(FakeLlm::scripted(vec![say_text("heard")]), &[spec("att", &[ATT], json!({}))], cap, |_| {}).await;
        let wav = store_blob(&w, "audio/wav", b"RIFFxxxxWAVE").await;
        say_with(&w, "c1", "t-1", "listen", vec![wav]).await.unwrap();
        let (_, error, _) = w.sink.last_end();
        assert_eq!(error.is_some(), fails, "{meta:?}: {error:?}");
        if fails {
            assert_eq!(error.as_deref(), Some(kubeclaw_coordinator::turn::AudioTranscriptionUnavailable.to_string().as_str()));
        }
    }
}

#[tokio::test]
async fn a_consumed_pdf_is_not_sent_natively_to_a_provider_that_reads_documents_and_consume_on_turn_pre_does_nothing() {
    let pdf = b"%PDF-1.4 tiny";
    let filter = json!({ATT: {"mime": ["application/pdf"]}});
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), consumed());
    let w = world(FakeLlm::scripted(vec![say_text("ok")]).with_documents(), &[spec("att", &[ATT], filter.clone())], cap, |_| {}).await;
    let a = store_blob(&w, "application/pdf", pdf).await;
    say_with(&w, "c1", "t-1", "read", vec![a]).await.unwrap();
    assert!(!model_text(&w.llm.requests()[0]).contains("kubeclaw_document"), "a consumed document is not native");
    // control: not consumed, the same provider receives it natively
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), None);
    let w = world(FakeLlm::scripted(vec![say_text("ok")]).with_documents(), &[spec("att", &[ATT], filter)], cap, |_| {}).await;
    let a = store_blob(&w, "application/pdf", pdf).await;
    say_with(&w, "c1", "t-1", "read", vec![a]).await.unwrap();
    assert!(model_text(&w.llm.requests()[0]).contains("kubeclaw_document"), "control: native when not consumed");
    // consume on on_turn_pre has no effect (an image stays inline)
    let cap = mail_cap().with_endpoint_answer(&ep("pre"), PRE, ok(json!([])), consumed());
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("pre", &[PRE], json!({}))], cap, |_| {}).await;
    let a = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-img-").await;
    say_with(&w, "c1", "t-1", "look", vec![a]).await.unwrap();
    assert!(has_image_block(&w.llm.requests()[0]));
}

#[tokio::test]
async fn a_hook_that_received_only_one_of_two_images_cannot_consume_the_other_and_the_consumed_one_keeps_its_label_and_row() {
    // the hook's mime filter admits only png; the jpeg is never sent to it, so it is never consumed
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), consumed());
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({ATT: {"mime": ["image/png"]}}))], cap, |_| {}).await;
    let png = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-png").await;
    let jpg = store_blob(&w, "image/jpeg", b"\xff\xd8\xff-jpeg").await;
    say_with(&w, "c1", "t-1", "two", vec![png.clone(), jpg]).await.unwrap();
    assert_eq!(args_to(&w, &ep("att"))[0]["attachments"].as_array().unwrap().len(), 1, "the hook received only the png (control)");
    let req = &w.llm.requests()[0];
    assert_eq!(image_blocks(req), 1, "only the jpeg (never received, never consumed) stays inline");
    // the consumed png keeps its label and handle in the prompt AND in the stored user row (so a later read_attachment works)
    let handle = kubeclaw_store::attachment_handle::handle_for(&png.sha256);
    assert!(label_in(req) && model_text(req).contains(&handle));
    assert!(rows(&w, "user").await.join("").contains(&png.sha256), "the persisted attachment row survives consumption");
}

#[tokio::test]
async fn the_same_bytes_attached_twice_are_both_withheld_when_the_hook_consumed_them() {
    let cap = mail_cap().with_endpoint_answer(&ep("att"), ATT, ok(json!([])), consumed());
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[spec("att", &[ATT], json!({}))], cap, |_| {}).await;
    let png = b"\x89PNG\r\n\x1a\n-twice";
    let first = store_blob_named(&w, "image/png", png, "a.png").await;
    let second = AttachmentRef { name: "b.png".into(), ..first.clone() }; // the same sha256 at a second index
    say_with(&w, "c1", "t-1", "twice", vec![first, second]).await.unwrap();
    let req = &w.llm.requests()[0];
    assert!(!has_image_block(req), "consumption is keyed by sha: both indices of identical bytes are withheld");
    assert_eq!(args_to(&w, &ep("att"))[0]["attachments"].as_array().unwrap().len(), 2, "the hook received both (control)");
}

#[tokio::test]
async fn an_image_one_hook_consumed_is_withheld_even_though_another_hook_received_it_and_did_not_consume() {
    let run = |consuming_meta: Option<Value>| async move {
        let cap = mail_cap()
            .with_endpoint_answer(&ep("eat"), ATT, ok(json!([])), consuming_meta)
            .with_endpoint_answer(&ep("look"), ATT, ok(text("a red square")), None);
        let w = world(
            FakeLlm::scripted(vec![say_text("ok")]),
            &[spec("eat", &[ATT], json!({})), spec("look", &[ATT], json!({}))],
            cap,
            |_| {},
        )
        .await;
        let a = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-both").await;
        say_with(&w, "c1", "t-1", "look", vec![a]).await.unwrap();
        assert_eq!(args_to(&w, &ep("eat")).len(), 1, "the first hook was called exactly once");
        assert_eq!(args_to(&w, &ep("look")).len(), 1, "the second hook was called exactly once");
        has_image_block(&w.llm.requests()[0])
    };
    assert!(run(None).await, "control: neither hook consumes, so the image stays inline");
    assert!(!run(consumed()).await, "one consuming hook withholds the sha from the prompt");
}

// ======================================================================= C: large by-handle items

const MIB: usize = 1024 * 1024;

/// `bytes` (a deterministic body just over 5 MiB) stored as a blob of `CHAN`; the harness DB has migration 0059.
fn large_body(seed: u8) -> Vec<u8> {
    vec![seed; 5 * MIB + 1]
}
fn by_handle_cfg() -> Value {
    json!({ATT: {"by_handle": true}})
}
/// By-handle AND a PDF filter: with no filter a large PDF is never sent (an absent filter means images and audio only).
fn by_handle_pdf_cfg() -> Value {
    json!({ATT: {"by_handle": true, "mime": ["application/pdf"]}})
}
fn extractor(hook_config: Value) -> CapSpec {
    // `uses.attachments` so the hook call carries a delegation it can fetch with (the e2e uses it; here the fake never fetches)
    CapSpec { name: "ex", hooks: &[ATT], hook_config, uses: json!({"llm": false, "capabilities": [], "attachments": true}) }
}
fn the_unhandled_text() -> String {
    kubeclaw_coordinator::turn::AttachmentTooLargeUnhandled.to_string()
}
fn first_att_arg(w: &W, who: &str) -> Value {
    args_to(w, &ep(who))[0]["attachments"][0].clone()
}

#[tokio::test]
async fn an_opted_in_hook_gets_a_handle_without_data_and_its_text_handles_the_item() {
    let body = large_body(1);
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("a 6 MiB report about leave")), None);
    let w = world(
        FakeLlm::scripted(vec![say_text("ok")]).with_documents(),
        &[extractor(json!({ATT: {"by_handle": true, "mime": ["application/pdf"]}}))],
        cap,
        |_| {},
    )
    .await;
    let a = store_blob_named(&w, "application/pdf", &body, "report.pdf").await;
    say_with(&w, "c1", "t-1", "summarise", vec![a.clone()]).await.unwrap();
    let got = first_att_arg(&w, "ex");
    assert_eq!(got["type"], "document");
    assert_eq!(got["handle"], kubeclaw_store::attachment_handle::handle_for(&a.sha256));
    assert!(got.get("data").is_none(), "no bytes in the hook call: {got}");
    assert_eq!((got["index"].as_u64(), got["size"].as_u64(), got["name"].as_str()), (Some(0), Some(body.len() as u64), Some("report.pdf")));
    assert_eq!(got["sha256"], a.sha256);
    // handled: the turn succeeds, the model request carries the hook text and the label only: no document block, no bytes
    assert!(w.sink.last_end().1.is_none());
    let wire = serde_json::to_string(&w.llm.requests()[0].messages).unwrap();
    assert!(wire.contains("a 6 MiB report about leave") && wire.contains("[attachment att_"), "{}", &wire[..wire.len().min(400)]);
    assert!(!wire.contains("kubeclaw_document") && wire.len() < 10_000, "the model never sees a large item's bytes ({} wire bytes)", wire.len());
    // the user row is persisted with the label (a later turn can list/read it)
    assert!(rows(&w, "user").await.join("").contains(&a.sha256));
}

#[tokio::test]
async fn a_hook_that_did_not_opt_in_or_whose_filter_does_not_match_is_not_called_for_a_large_item() {
    // not opted in: no call, and with no other hook the turn is refused with the fixed text and nothing is persisted
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("should never run")), None);
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[extractor(json!({ATT: {"mime": ["application/pdf"]}}))], cap, |_| {}).await;
    let a = store_blob(&w, "application/pdf", &large_body(2)).await;
    say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
    assert!(args_to(&w, &ep("ex")).is_empty(), "a non-opted hook never sees a large item");
    assert_eq!(w.sink.last_end().1.as_deref(), Some(the_unhandled_text().as_str()));
    assert!(rows(&w, "user").await.is_empty(), "the refused message never reaches the history");
    assert!(w.llm.requests().is_empty());
    // opted in but the filter does not admit the type: not called either (control: the same row IS called for a matching type below)
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("x")), None);
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[extractor(json!({ATT: {"by_handle": true, "mime": ["image/*"]}}))], cap, |_| {}).await;
    let a = store_blob(&w, "application/pdf", &large_body(3)).await;
    say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
    assert!(args_to(&w, &ep("ex")).is_empty());
    assert_eq!(w.sink.last_end().1.as_deref(), Some(the_unhandled_text().as_str()));
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("x")), None);
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[extractor(json!({ATT: {"by_handle": true, "mime": ["image/*"]}}))], cap, |_| {}).await;
    let a = store_blob(&w, "image/png", &large_body(4)).await;
    say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
    assert_eq!(args_to(&w, &ep("ex")).len(), 1, "control: a matching large image is sent");
}

#[tokio::test]
async fn a_large_item_nobody_handled_fails_typed_and_consume_or_text_handles_it_but_an_error_fails_closed() {
    for (answer, meta, handled) in [
        (ok(json!([])), None, false),
        (ok(text("   ")), None, false),
        (ok(json!([])), Some(json!({"kubeclaw/consumed": true})), true),
        (ok(json!([])), Some(json!({"kubeclaw/consumed": "true"})), false),
        (ok(text("words")), None, true),
    ] {
        let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, answer, meta.clone());
        let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[extractor(by_handle_cfg())], cap, |_| {}).await;
        let a = store_blob(&w, "image/png", &large_body(5)).await;
        say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
        let (_, error, _) = w.sink.last_end();
        assert_eq!(error.is_none(), handled, "{meta:?}: {error:?}");
        if !handled {
            assert_eq!(error.as_deref(), Some(the_unhandled_text().as_str()));
            assert!(rows(&w, "user").await.is_empty() && w.llm.requests().is_empty());
        }
    }
    // an isError result fails closed like any on_attachment, with the generic error, not the unhandled text
    let failing = CallResult { content: json!([]), is_error: true, structured_content: None };
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, failing, Some(json!({"kubeclaw/consumed": true})));
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[extractor(by_handle_cfg())], cap, |_| {}).await;
    let a = store_blob(&w, "image/png", &large_body(6)).await;
    say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
    let error = w.sink.last_end().1.expect("fails closed");
    assert_ne!(error, the_unhandled_text());
    assert!(w.llm.requests().is_empty());
}

#[tokio::test]
async fn a_large_audio_needs_its_transcript_and_the_audio_error_wins_when_there_is_none() {
    let with_text = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("hello world transcript")), None);
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[extractor(by_handle_cfg())], with_text, |_| {}).await;
    let wav = store_blob(&w, "audio/wav", &large_body(7)).await;
    say_with(&w, "c1", "t-1", "listen", vec![wav]).await.unwrap();
    assert!(w.sink.last_end().1.is_none());
    assert_eq!(first_att_arg(&w, "ex")["type"], "audio");
    let none = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(json!([])), None);
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[extractor(by_handle_cfg())], none, |_| {}).await;
    let wav = store_blob(&w, "audio/wav", &large_body(8)).await;
    say_with(&w, "c1", "t-1", "listen", vec![wav]).await.unwrap();
    assert_eq!(
        w.sink.last_end().1.as_deref(),
        Some(kubeclaw_coordinator::turn::AudioTranscriptionUnavailable.to_string().as_str()),
        "the audio check runs first"
    );
}

#[tokio::test]
async fn a_small_image_beside_a_large_pdf_still_goes_inline_and_indices_stay_the_inbound_positions() {
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("pdf summary")), None);
    let w = world(
        FakeLlm::scripted(vec![say_text("ok")]),
        &[extractor(json!({ATT: {"by_handle": true, "mime": ["application/pdf", "image/*"]}}))],
        cap,
        |_| {},
    )
    .await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-small").await;
    let pdf = store_blob(&w, "application/pdf", &large_body(9)).await;
    say_with(&w, "c1", "t-1", "both", vec![img.clone(), pdf.clone()]).await.unwrap();
    let req = &w.llm.requests()[0];
    assert!(has_image_block(req), "the small image is inline (positive control for the probe)");
    let attachments = args_to(&w, &ep("ex"))[0]["attachments"].as_array().unwrap().clone();
    assert_eq!(attachments.len(), 2, "one hook receives both kinds");
    assert_eq!(
        (attachments[0]["index"].as_u64(), attachments[0]["data"].is_string(), attachments[0].get("handle")),
        (Some(0), true, None),
        "the small image keeps data"
    );
    assert_eq!(
        (attachments[1]["index"].as_u64(), attachments[1].get("data"), attachments[1]["handle"].is_string()),
        (Some(1), None, true),
        "the large PDF is a handle at its inbound position"
    );
    assert!(serde_json::to_string(&req.messages).unwrap().len() < 10_000, "no large bytes in the model request");
    // swapped order: the large item at index 0 and the small one at index 1 keep those positions
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("pdf summary")), None);
    let w = world(
        FakeLlm::scripted(vec![say_text("ok")]),
        &[extractor(json!({ATT: {"by_handle": true, "mime": ["application/pdf", "image/*"]}}))],
        cap,
        |_| {},
    )
    .await;
    let pdf = store_blob(&w, "application/pdf", &large_body(12)).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-small2").await;
    say_with(&w, "c1", "t-1", "swapped", vec![pdf, img]).await.unwrap();
    let a = args_to(&w, &ep("ex"))[0]["attachments"].as_array().unwrap().clone();
    assert_eq!((a[0]["index"].as_u64(), a[0]["handle"].is_string(), a[1]["index"].as_u64(), a[1]["data"].is_string()), (Some(0), true, Some(1), true));
}

#[tokio::test]
async fn read_attachment_refuses_a_large_handle_by_its_size_and_list_attachments_still_lists_it() {
    use kubeclaw_coordinator::{ListAttachmentsBuiltin, ReadAttachmentBuiltin};
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(json!([])), Some(json!({"kubeclaw/consumed": true})));
    let w = world(FakeLlm::scripted(vec![say_text("stored")]), &[extractor(by_handle_pdf_cfg())], cap, |d| {
        let pool = d.pool.clone();
        d.builtins = vec![Arc::new(ReadAttachmentBuiltin::new(pool.clone())), Arc::new(ListAttachmentsBuiltin::new(pool))];
    })
    .await;
    for res in ["tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"] {
        common::grant_role(&w.pool, "user", &w.alice.0.to_string(), "invoke", res).await;
        common::grant_role(&w.pool, "channel_instance", CHAN, "invoke", res).await;
    }
    let a = store_blob_named(&w, "application/pdf", &large_body(10), "big.pdf").await;
    say_with(&w, "c1", "t-1", "here", vec![a.clone()]).await.unwrap();
    let handle = kubeclaw_store::attachment_handle::handle_for(&a.sha256);
    // a later turn: the model tries to read it
    let w2 = world_reusing(&w, vec![
        common::tool_call("r1", "kubeclaw/read_attachment", json!({"handle": handle})),
        common::tool_call("l1", "kubeclaw/list_attachments", json!({})),
        say_text("done"),
    ]);
    say(&w2, "c1", "t-2", "read it").await.unwrap();
    let reqs = w2.llm.requests();
    let read_text = serde_json::to_string(&common::result_block(&reqs[1], "r1")).unwrap();
    assert!(read_text.contains("attachment_too_large_to_read"), "{read_text}");
    assert!(!read_text.contains("kubeclaw_document") && !read_text.contains("attached"), "nothing was staged: {read_text}");
    let list_text = serde_json::to_string(&common::result_block(&reqs[2], "l1")).unwrap();
    assert!(list_text.contains(&handle) && list_text.contains("big.pdf"), "{list_text}");
}

#[tokio::test]
async fn a_large_attachment_cannot_enter_a_tool_workspace_and_the_call_never_reaches_the_runner() {
    use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
    let runner = Arc::new(FakeJobRunner::new(HashMap::from([("ws_tool".to_string(), JobResult::Ok(json!({"content": [], "isError": false})))])));
    let r2 = runner.clone();
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("summary")), None);
    let w = world(
        FakeLlm::scripted(vec![common::tool_call("w1", "ws_tool", json!({})), say_text("done")]),
        &[extractor(by_handle_pdf_cfg())],
        cap,
        move |d| d.jobs = r2,
    )
    .await;
    common::insert_tool(&w.pool, "ws_tool").await;
    sqlx::query("UPDATE tool_manifest SET needs_workspace = true WHERE name = 'ws_tool'").execute(&w.pool).await.unwrap();
    grant_both(&w.pool, &w.alice, CHAN, "tool:ws_tool").await;
    let a = store_blob(&w, "application/pdf", &large_body(11)).await;
    say_with(&w, "c1", "t-1", "use the tool", vec![a]).await.unwrap();
    assert!(runner.received_for("ws_tool").is_empty(), "the call is refused before any Job is created");
    let tool_rows = rows(&w, "tool").await.join("");
    assert!(tool_rows.contains("a large attachment cannot be placed in the tool workspace; fetch it by handle"), "{tool_rows}");
    // control: with a small attachment the same tool does reach the runner
    let runner = Arc::new(FakeJobRunner::new(HashMap::from([("ws_tool".to_string(), JobResult::Ok(json!({"content": [], "isError": false})))])));
    let r2 = runner.clone();
    let w = world(FakeLlm::scripted(vec![common::tool_call("w1", "ws_tool", json!({})), say_text("done")]), &[], mail_cap(), move |d| d.jobs = r2).await;
    common::insert_tool(&w.pool, "ws_tool").await;
    sqlx::query("UPDATE tool_manifest SET needs_workspace = true WHERE name = 'ws_tool'").execute(&w.pool).await.unwrap();
    grant_both(&w.pool, &w.alice, CHAN, "tool:ws_tool").await;
    let a = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-small").await;
    say_with(&w, "c1", "t-1", "use the tool", vec![a]).await.unwrap();
    assert_eq!(runner.received_for("ws_tool").len(), 1);
}

#[tokio::test]
async fn an_unfiltered_by_handle_hook_gets_a_large_image_but_not_a_large_pdf_and_the_pdf_turn_fails_unhandled() {
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("x")), None);
    let w = world(FakeLlm::scripted(vec![say_text("never")]), &[extractor(by_handle_cfg())], cap, |_| {}).await;
    let pdf = store_blob(&w, "application/pdf", &large_body(13)).await;
    say_with(&w, "c1", "t-1", "go", vec![pdf]).await.unwrap();
    assert!(args_to(&w, &ep("ex")).is_empty(), "no filter: a document is not selected, large or not");
    assert_eq!(w.sink.last_end().1.as_deref(), Some(the_unhandled_text().as_str()));
    // positive control: the same row, same config, is called for a large image
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("x")), None);
    let w = world(FakeLlm::scripted(vec![say_text("ok")]), &[extractor(by_handle_cfg())], cap, |_| {}).await;
    let img = store_blob(&w, "image/png", &large_body(14)).await;
    say_with(&w, "c1", "t-1", "go", vec![img]).await.unwrap();
    assert_eq!(args_to(&w, &ep("ex")).len(), 1);
    assert!(w.sink.last_end().1.is_none());
}

#[tokio::test]
async fn a_hook_that_did_not_receive_a_large_item_cannot_consume_it() {
    // "recv" opts in and receives the PDF but says nothing; "eat" has no by_handle, so it is never sent the large PDF and its
    // consumed:true answer (which it would give if called) must not cover the item
    let cap = mail_cap()
        .with_endpoint_answer(&ep("recv"), ATT, ok(json!([])), None)
        .with_endpoint_answer(&ep("eat"), ATT, ok(json!([])), Some(json!({"kubeclaw/consumed": true})));
    let w = world(
        FakeLlm::scripted(vec![say_text("never")]),
        &[
            CapSpec { name: "recv", hooks: &[ATT], hook_config: by_handle_pdf_cfg(), uses: json!({"llm": false, "capabilities": [], "attachments": true}) },
            spec("eat", &[ATT], json!({ATT: {"mime": ["application/pdf"]}})),
        ],
        cap,
        |_| {},
    )
    .await;
    let a = store_blob(&w, "application/pdf", &large_body(15)).await;
    say_with(&w, "c1", "t-1", "go", vec![a]).await.unwrap();
    assert_eq!(args_to(&w, &ep("recv")).len(), 1, "positive control: the receiving hook was called");
    assert!(args_to(&w, &ep("eat")).is_empty(), "the non-opted hook was not sent the large item");
    assert_eq!(w.sink.last_end().1.as_deref(), Some(the_unhandled_text().as_str()));
    assert!(rows(&w, "user").await.is_empty());
}

#[tokio::test]
async fn read_attachment_decides_a_large_row_by_the_row_size_before_any_bytes_are_loaded() {
    use kubeclaw_coordinator::ReadAttachmentBuiltin;
    let cap = mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(json!([])), Some(json!({"kubeclaw/consumed": true})));
    let w = world(FakeLlm::scripted(vec![say_text("stored")]), &[extractor(by_handle_pdf_cfg())], cap, |d| {
        d.builtins = vec![Arc::new(ReadAttachmentBuiltin::new(d.pool.clone()))];
    })
    .await;
    let res = "tool:kubeclaw/read_attachment";
    common::grant_role(&w.pool, "user", &w.alice.0.to_string(), "invoke", res).await;
    common::grant_role(&w.pool, "channel_instance", CHAN, "invoke", res).await;
    let a = store_blob(&w, "application/pdf", &large_body(16)).await;
    say_with(&w, "c1", "t-1", "here", vec![a.clone()]).await.unwrap();
    // The stored bytes are now gone while the row still says 5 MiB + 1: a check on loaded bytes would pass the read, a check on the
    // row refuses it. (The size = octet_length(bytes) CHECK (auto-named blob_check) is dropped only to set up this state.)
    sqlx::query("ALTER TABLE blob DROP CONSTRAINT blob_check").execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE blob SET bytes = ''::bytea WHERE sha256 = $1").bind(&a.sha256).execute(&w.pool).await.unwrap();
    let handle = kubeclaw_store::attachment_handle::handle_for(&a.sha256);
    let w2 = world_reusing(&w, vec![common::tool_call("r1", "kubeclaw/read_attachment", json!({"handle": handle})), say_text("done")]);
    say(&w2, "c1", "t-2", "read it").await.unwrap();
    let read_text = serde_json::to_string(&common::result_block(&w2.llm.requests()[1], "r1")).unwrap();
    assert!(read_text.contains("attachment_too_large_to_read"), "{read_text}");
}

// ======================================================================= C17: in-flight handles

use kubeclaw_coordinator::{CallContext, UserCredentialToken};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Fetched {
    pub tool: String,
    pub handle: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub name: Option<String>,
    pub len: usize,
    pub sha256: String,
    /// `deps.pending_attachments.len()` when the fetch ran: the turn was registered while its hook ran.
    pub registered: usize,
}

/// A capability client that, inside every `on_attachment` call, GETs the gateway for each block's handle (a large block's `handle`, or
/// `handle_for(sha256)` of an inline block) with the delegation it was given, and inside `on_turn_pre` fetches `pre_handle`. Then it
/// answers like the wrapped fake. Hooks are dispatched through `call_tool_with_meta` (turn/hooks.rs).
pub struct Fetching {
    pub inner: Arc<FakeCapability>,
    pub gateway: std::sync::OnceLock<String>,
    pub pending: std::sync::OnceLock<Arc<kubeclaw_coordinator::turn::live::PendingAttachments>>,
    pub fetched: Mutex<Vec<Fetched>>,
    pub pre_handle: Mutex<Option<String>>,
}
impl Fetching {
    pub fn new(inner: Arc<FakeCapability>) -> Arc<Self> {
        Arc::new(Self { inner, gateway: Default::default(), pending: Default::default(), fetched: Default::default(), pre_handle: Default::default() })
    }
    async fn fetch(&self, tool: &str, handle: &str, delegation: Option<&str>) {
        use sha2::Digest;
        let (Some(base), Some(token)) = (self.gateway.get(), delegation) else {
            let none = Fetched { tool: tool.into(), handle: handle.into(), status: 0, content_type: None, name: None, len: 0, sha256: String::new(), registered: 0 };
            self.fetched.lock().unwrap().push(none);
            return;
        };
        let resp = reqwest::Client::new().get(format!("{base}/v1/attachments/{handle}")).header("x-kubeclaw-delegation", token).send().await.unwrap();
        let status = resp.status().as_u16();
        let h = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        let (content_type, name) = (h("content-type"), h("x-kubeclaw-attachment-name"));
        let body = resp.bytes().await.unwrap();
        let registered = self.pending.get().map_or(usize::MAX, |p| p.len());
        let sha256 = format!("{:x}", sha2::Sha256::digest(&body));
        self.fetched.lock().unwrap().push(Fetched { tool: tool.into(), handle: handle.into(), status, content_type, name, len: body.len(), sha256, registered });
    }
}
#[async_trait::async_trait]
impl CapabilityClient for Fetching {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.inner.list_tools(endpoint, token).await
    }
    async fn call_tool(&self, endpoint: &str, token: &str, tool: &str, arguments: Value, delegation: Option<&str>, call: &CallContext) -> anyhow::Result<CallResult> {
        self.inner.call_tool(endpoint, token, tool, arguments, delegation, call).await
    }
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_meta(&self, endpoint: &str, token: &str, tool: &str, arguments: Value, delegation: Option<&str>, user_credentials: Option<&UserCredentialToken>, call: &CallContext) -> anyhow::Result<kubeclaw_coordinator::CallOutcome> {
        let mut handles: Vec<String> = Vec::new();
        if tool == ATT {
            for a in arguments["attachments"].as_array().into_iter().flatten() {
                let h = a["handle"].as_str().map(str::to_string).or_else(|| a["sha256"].as_str().map(kubeclaw_store::attachment_handle::handle_for));
                handles.extend(h);
            }
        } else if tool == PRE {
            handles.extend(self.pre_handle.lock().unwrap().clone());
        }
        for h in handles {
            self.fetch(tool, &h, delegation).await;
        }
        self.inner.call_tool_with_meta(endpoint, token, tool, arguments, delegation, user_credentials, call).await
    }
}

/// A client whose `on_attachment` call records the registry size and then PANICS (a bug in the turn path unwinding the task).
pub struct Panicking {
    pub inner: Arc<FakeCapability>,
    pub pending: Arc<kubeclaw_coordinator::turn::live::PendingAttachments>,
    pub seen_during_hook: Mutex<Option<usize>>,
}
#[async_trait::async_trait]
impl CapabilityClient for Panicking {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.inner.list_tools(endpoint, token).await
    }
    async fn call_tool(&self, endpoint: &str, token: &str, tool: &str, arguments: Value, delegation: Option<&str>, call: &CallContext) -> anyhow::Result<CallResult> {
        self.inner.call_tool(endpoint, token, tool, arguments, delegation, call).await
    }
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_meta(&self, endpoint: &str, token: &str, tool: &str, arguments: Value, delegation: Option<&str>, user_credentials: Option<&UserCredentialToken>, call: &CallContext) -> anyhow::Result<kubeclaw_coordinator::CallOutcome> {
        if tool == ATT {
            *self.seen_during_hook.lock().unwrap() = Some(self.pending.len());
            panic!("a panic inside the hook phase");
        }
        self.inner.call_tool_with_meta(endpoint, token, tool, arguments, delegation, user_credentials, call).await
    }
}

/// Serves the gateway of `w` on an ephemeral port, sharing the turn's keyring, live-turn set and pending registry; wires `f` to it.
pub async fn serve_gateway(w: &W, f: &Fetching) -> String {
    use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
    let state = Arc::new(
        GatewayState::try_new(
            w.pool.clone(),
            w.deps.policy.clone(),
            w.deps.keyring.clone(),
            w.deps.live_turns.clone(),
            GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap()
        .with_pending_attachments(w.deps.pending_attachments.clone()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let base = format!("http://{addr}");
    f.gateway.set(base.clone()).unwrap();
    assert!(f.pending.set(w.deps.pending_attachments.clone()).is_ok());
    base
}

/// A turn-mode delegation for alice acting through capability `via` on turn `turn` of conversation `conv`.
fn turn_delegation(w: &W, via: &str, turn: &str, conv: &str) -> String {
    let mut claims = kubeclaw_broker::DelegationClaims { tree: None, cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: w.alice.0.to_string(),
        via: format!("capability:{via}"),
        mode: kubeclaw_broker::DelegationMode::Turn,
        turn_id: Some(turn.into()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some(conv.into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    common::bind_call(&w.deps.live_turns, &mut claims);
    w.deps.keyring.as_ref().unwrap().mint_delegation(&claims, Duration::from_secs(60)).unwrap()
}
async fn fetch_status(base: &str, handle: &str, token: String) -> (u16, usize) {
    let resp = reqwest::Client::new().get(format!("{base}/v1/attachments/{handle}")).header("x-kubeclaw-delegation", token).send().await.unwrap();
    (resp.status().as_u16(), resp.bytes().await.unwrap().len())
}

fn att_hook(who: &'static str) -> CapSpec {
    CapSpec { name: who, hooks: &[ATT], hook_config: json!({ATT: {"by_handle": true, "mime": ["application/pdf", "image/*"]}}), uses: json!({"llm": false, "capabilities": [], "attachments": true}) }
}
async fn allow_reasons(w: &W) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource LIKE 'attachment:%' AND verdict = 'allow' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_on_attachment_hook_fetches_its_large_and_its_inline_item_mid_call_and_the_registry_empties_after() {
    let large = large_body(21);
    let inline = b"\x89PNG\r\n\x1a\n-inline-image".to_vec();
    let inner = Arc::new(mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("handled")), None));
    let fetching = Fetching::new(inner.clone());
    let w = world_with(FakeLlm::scripted(vec![say_text("ok")]), &[att_hook("ex")], inner, Some(fetching.clone() as Arc<dyn CapabilityClient>), |_| {}).await;
    serve_gateway(&w, &fetching).await;
    let big = store_blob_named(&w, "application/pdf", &large, "big.pdf").await;
    let small = store_blob_named(&w, "image/png", &inline, "tiny.png").await;
    say_with(&w, "c1", "t-1", "both", vec![big.clone(), small.clone()]).await.unwrap();
    assert!(w.sink.last_end().1.is_none(), "{:?}", w.sink.last_end().1);
    let got = fetching.fetched.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "{got:?}");
    for (f, (r, bytes)) in got.iter().zip([(&big, &large), (&small, &inline)]) {
        assert_eq!(f.status, 200, "{f:?}");
        assert_eq!(f.handle, kubeclaw_store::attachment_handle::handle_for(&r.sha256));
        assert_eq!((f.len, f.sha256.as_str()), (bytes.len(), r.sha256.as_str()), "the fetched bytes are exactly the upload: {f:?}");
        assert!(f.registered >= 1, "the turn was registered while its hook ran: {f:?}");
    }
    assert_eq!(got[0].content_type.as_deref(), Some("application/pdf"));
    assert_eq!(got[0].name.as_deref(), Some("UTF-8''big.pdf"));
    assert_eq!(allow_reasons(&w).await, ["message_id=pending", "message_id=pending"]);
    // the turn ended: the registry is empty, and the BOUND row serves the handle now (a fresh live turn's token)
    assert_eq!(w.deps.pending_attachments.len(), 0);
    let _live = w.deps.live_turns.register("t-after", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (status, len) = fetch_status(fetching.gateway.get().unwrap(), &got[0].handle, turn_delegation(&w, "ex", "t-after", "c1")).await;
    assert_eq!((status, len), (200, large.len()));
    let reasons = allow_reasons(&w).await;
    assert!(reasons.last().unwrap().starts_with("message_id=") && reasons.last().unwrap() != "message_id=pending", "{reasons:?}");
}

#[tokio::test]
async fn an_on_turn_pre_hook_fetches_the_pending_item_during_its_phase() {
    let inner = Arc::new(mail_cap());
    let fetching = Fetching::new(inner.clone());
    let pre = CapSpec { name: "pre", hooks: &[PRE], hook_config: json!({}), uses: json!({"llm": false, "capabilities": [], "attachments": true}) };
    let w = world_with(FakeLlm::scripted(vec![say_text("ok")]), &[pre], inner, Some(fetching.clone() as Arc<dyn CapabilityClient>), |_| {}).await;
    serve_gateway(&w, &fetching).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-pre-phase").await;
    *fetching.pre_handle.lock().unwrap() = Some(kubeclaw_store::attachment_handle::handle_for(&img.sha256));
    say_with(&w, "c1", "t-1", "look", vec![img.clone()]).await.unwrap();
    let got = fetching.fetched.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].tool.as_str(), got[0].status, got[0].sha256.as_str()), (PRE, 200, img.sha256.as_str()));
}

#[tokio::test]
async fn a_refused_turn_leaves_no_registry_entry_no_history_row_and_the_handle_is_a_404_afterwards() {
    let inner = Arc::new(
        mail_cap()
            .with_endpoint_answer(&ep("ex"), ATT, ok(text("handled")), None)
            .with_endpoint_answer(&ep("deny"), PRE, ok(json!([])), Some(json!({"kubeclaw/verdict": "deny"}))),
    );
    let fetching = Fetching::new(inner.clone());
    let w = world_with(
        FakeLlm::scripted(vec![say_text("never")]),
        &[att_hook("ex"), spec("deny", &[PRE], json!({}))],
        inner,
        Some(fetching.clone() as Arc<dyn CapabilityClient>),
        |_| {},
    )
    .await;
    serve_gateway(&w, &fetching).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-denied").await;
    say_with(&w, "c1", "t-1", "look", vec![img.clone()]).await.unwrap();
    assert_eq!(fetching.fetched.lock().unwrap()[0].status, 200, "the hook fetched before the guard denied (control)");
    assert!(w.sink.last_end().1.is_some(), "the guard denied the turn");
    assert_eq!(w.deps.pending_attachments.len(), 0, "no registry entry");
    assert!(rows(&w, "user").await.is_empty(), "no history row");
    // a fresh live turn in the same conversation can no longer fetch it: not pending, never bound
    let _live = w.deps.live_turns.register("t-2", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let handle = kubeclaw_store::attachment_handle::handle_for(&img.sha256);
    assert_eq!(fetch_status(fetching.gateway.get().unwrap(), &handle, turn_delegation(&w, "ex", "t-2", "c1")).await.0, 404);
}

#[tokio::test]
async fn the_entry_is_removed_on_a_deadline_a_cancel_and_a_turn_with_no_attachments_registers_nothing() {
    use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
    // deadline: the hook sleeps past a 3 s turn deadline
    let inner = Arc::new(mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("slow")), None).with_delay(&ep("ex"), Duration::from_secs(30)));
    let w = world_with(FakeLlm::scripted(vec![say_text("never")]), &[att_hook("ex")], inner, None, |d| d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(3)))).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-slow").await;
    tokio::time::timeout(Duration::from_secs(60), say_with(&w, "c1", "t-1", "go", vec![img.clone()])).await.expect("the deadline must fire").unwrap();
    assert!(!args_to(&w, &ep("ex")).is_empty(), "control: the hook was reached (so the entry existed) before the deadline");
    assert_eq!(w.deps.pending_attachments.len(), 0, "removed on a deadline");
    // cancel: the owner cancels while the hook sleeps
    let inner = Arc::new(mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("slow")), None).with_delay(&ep("ex"), Duration::from_secs(30)));
    let w = world_with(FakeLlm::scripted(vec![say_text("never")]), &[att_hook("ex")], inner, None, |_| {}).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-cancel").await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let owner = Owner::new(w.alice, "");
    let key = SlotKey::new(CHAN, "c1");
    let slot = match w.deps.turn_control.enter(key.clone(), Admission { turn_id: ctx.turn_id.0.clone(), owner: owner.clone(), idempotency_key: None }) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let d = w.deps.clone();
    let run = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&d, ctx, Some("go".into()), vec![img]).await
    });
    wait_until(|| !args_to(&w, &ep("ex")).is_empty()).await;
    assert_eq!(w.deps.pending_attachments.len(), 1, "registered while the hook sleeps (control)");
    w.deps.turn_control.cancel_for_owner(&key, &owner, Canceller::Principal(w.alice));
    tokio::time::timeout(Duration::from_secs(30), run).await.expect("hang guard").unwrap().unwrap();
    assert_eq!(w.deps.pending_attachments.len(), 0, "removed on a cancel");
    // a text-only turn (no attachments) registers nothing at any point
    let w = world_with(FakeLlm::scripted(vec![say_text("ok")]), &[], Arc::new(mail_cap()), None, |_| {}).await;
    say(&w, "c1", "t-1", "just text").await.unwrap();
    assert_eq!(w.deps.pending_attachments.len(), 0);
}

#[tokio::test]
async fn a_panic_in_the_hook_phase_unwinds_the_turn_and_still_leaves_the_registry_empty() {
    let inner = Arc::new(mail_cap().with_endpoint_answer(&ep("ex"), ATT, ok(text("never")), None));
    // the client watches the SAME registry the turn registers into
    let pending: Arc<kubeclaw_coordinator::turn::live::PendingAttachments> = Default::default();
    let panicking = Arc::new(Panicking { inner: inner.clone(), pending: pending.clone(), seen_during_hook: Mutex::new(None) });
    let w = world_with(FakeLlm::scripted(vec![say_text("never")]), &[att_hook("ex")], inner, Some(panicking.clone() as Arc<dyn CapabilityClient>), |d| d.pending_attachments = pending.clone()).await;
    let img = store_blob(&w, "image/png", b"\x89PNG\r\n\x1a\n-panic").await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let deps = w.deps.clone();
    let joined = tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), vec![img]).await }).await;
    assert!(joined.is_err(), "control: the panic unwound the turn task (a hook failure alone would be an Ok/Err result)");
    assert_eq!(*panicking.seen_during_hook.lock().unwrap(), Some(1), "control: the entry existed while the hook ran");
    assert_eq!(w.deps.pending_attachments.len(), 0, "the guard dropped on the unwind");
}


#[tokio::test]
async fn an_include_rich_guard_sees_an_on_turn_pre_hook_link() {
    let cap = mail_cap()
        .with_endpoint_answer(&ep("pre"), PRE, ok(json!([link_block("https://hook.example.com/a", "a")])), None)
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(
        FakeLlm::scripted(vec![say_text("ok")]),
        &[spec("pre", &[PRE], json!({})), spec("ga", &[REPLY], json!({REPLY: {"include_rich": true}}))],
        cap,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "hi").await.unwrap();
    assert_eq!(
        args_to(&w, &ep("ga"))[0]["rich"],
        json!({"attachments": [], "links": [{"uri": "https://hook.example.com/a", "title": "a"}]}),
        "hook-supplied links are part of the reviewed set"
    );
    assert_eq!(w.sink.last_end().2.consulted_links.len(), 1, "a pass delivers it");
}

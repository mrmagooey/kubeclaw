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
    CallResult { content, is_error: false }
}
pub fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
pub fn say_text(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.into()), StreamEvent::End { stop_reason: "end_turn".into() }]
}
pub fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}) }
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
    let failing = CallResult { content: json!([]), is_error: true };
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

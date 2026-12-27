//! Retained attachment text through a real `run_turn` (docs/specs/2026-11-08-v2-retained-attachment-text.md 6, 7, 12): real Postgres,
//! `FakeLlm`, `FakeCapability`. The write path (hook -> `message_attachment.retained`) comes first; the read path
//! (`read_attachment`, `list_attachments`) is appended by a later task. Every "X was not stored" assertion sits next to a control that
//! proves the probe can see a stored value (the same fixture, with the opt-in).
#![allow(dead_code)] // fields and helpers are shared with the read-path tests appended by a later task
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use common::{done, grant_both, insert_channel, insert_user, rich_deps, seed_capability, shared_log_buf, turn_ctx, RecordingSink};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, ListAttachmentsBuiltin, McpTool, ReadAttachmentBuiltin, RouteOutcome, TurnDeps,
};
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-rt";
const ATT: &str = "kubeclaw.on_attachment";
const MIB: usize = 1024 * 1024;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<RecordingSink>,
    fake: Arc<FakeCapability>,
    deps: TurnDeps,
}

struct Cap {
    name: &'static str,
    hooks: &'static [&'static str],
    hook_config: Value,
}
fn cap(name: &'static str, hook_config: Value) -> Cap {
    Cap { name, hooks: &[ATT], hook_config }
}

fn ep(name: &str) -> String {
    format!("http://{name}.test/mcp")
}
fn ok(content: Value) -> CallResult {
    CallResult { content, is_error: false, structured_content: None }
}
fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
fn retain_meta(entries: Value) -> Option<Value> {
    Some(json!({"kubeclaw/retain": entries}))
}
fn peek_cap() -> FakeCapability {
    FakeCapability::new(
        vec![McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("peek".to_string(), ok(text("peeked")))]),
    )
}

/// alice on `CHAN` with the given hook capabilities (all granted), both attachment built-ins registered and granted.
async fn world(llm: FakeLlm, caps: &[Cap], fake: FakeCapability) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    for c in caps {
        seed_capability(&pool, c.name, &ep(c.name), c.hooks).await;
        sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
            .bind(c.name)
            .bind(&c.hook_config)
            .execute(&pool)
            .await
            .unwrap();
        grant_both(&pool, &alice, CHAN, &format!("capability:{}", c.name)).await;
    }
    for res in ["tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"] {
        grant_both(&pool, &alice, CHAN, res).await;
    }
    let sink = Arc::new(RecordingSink::default());
    let fake = Arc::new(fake);
    let mut deps = rich_deps(pool.clone(), Arc::new(llm), fake.clone(), sink.clone());
    deps.builtins = vec![
        Arc::new(ReadAttachmentBuiltin::new(pool.clone())),
        Arc::new(ListAttachmentsBuiltin::new(pool.clone())),
    ];
    W { pool, _g: g, alice, sink, fake, deps }
}

async fn say(w: &W, conv: &str, msg: &str, attachments: Vec<AttachmentRef>) -> anyhow::Result<RouteOutcome> {
    run_turn(&w.deps, turn_ctx(&w.pool, w.alice, CHAN, conv).await, Some(msg.to_string()), attachments).await
}

/// Stores `bytes` as a blob of `CHAN` and returns the inbound reference to it.
async fn store_blob(pool: &PgPool, mime: &str, bytes: &[u8], name: &str) -> AttachmentRef {
    use sha2::Digest;
    let sha = format!("{:x}", sha2::Sha256::digest(bytes));
    kubeclaw_store::attachment::insert_blob(pool, CHAN, &sha, mime, bytes.len() as i64, bytes).await.unwrap();
    AttachmentRef { uri: format!("blob:sha256:{sha}"), name: name.to_string(), mime: mime.to_string(), size: bytes.len() as u64, sha256: sha }
}

/// A body just over the 5 MiB inline cap (a large item: the hook gets a handle, never the bytes).
fn large_body(seed: u8) -> Vec<u8> {
    vec![seed; 5 * MIB + 1]
}

/// `(ord, retained)` of every binding, oldest message first.
async fn bindings(pool: &PgPool) -> Vec<(i32, Option<Value>)> {
    sqlx::query_as("SELECT ord, retained FROM message_attachment ORDER BY message_id, ord").fetch_all(pool).await.unwrap()
}
async fn user_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message WHERE role = 'user'").fetch_one(pool).await.unwrap()
}

/// The formatted log lines that mention the capability `needle` as a whole name: the log buffer is shared by every test of the binary, and
/// a name that is a prefix of another (`rt-audio`, `rt-audio2`) must not match it, so an occurrence only counts when the next character
/// cannot continue a name.
fn log_lines(log: &Arc<Mutex<Vec<u8>>>, needle: &str) -> Vec<String> {
    let whole_name = |l: &str| {
        l.match_indices(needle).any(|(at, _)| !l[at + needle.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
    };
    String::from_utf8_lossy(&log.lock().unwrap()).lines().filter(|l| whole_name(l)).map(str::to_string).collect()
}

fn opted_in() -> Value {
    json!({ATT: {"retain": true}})
}

// ======================================================================= write path

#[tokio::test]
async fn a_retaining_hook_with_the_opt_in_stores_text_on_the_user_row() {
    let log = shared_log_buf();
    let fake = peek_cap().with_endpoint_answer(
        &ep("rt-ok"),
        ATT,
        ok(text("a red square")),
        retain_meta(json!([{"index": 0, "text": "SECRET-RT-OK a red square"}])),
    );
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-ok", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none());
    assert_eq!(bindings(&w.pool).await, vec![(0, Some(json!([{"by": "rt-ok", "text": "SECRET-RT-OK a red square"}])))]);
    // D16: one info line per stored item, after the row is persisted, never the text
    let lines = log_lines(&log, "rt-ok");
    assert!(lines.iter().any(|l| l.contains("retained text stored")), "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains("SECRET-RT-OK")), "the text is never logged: {lines:?}");
}

#[tokio::test]
async fn a_hook_without_the_opt_in_stores_nothing_and_the_turn_succeeds() {
    let log = shared_log_buf();
    let fake = peek_cap().with_endpoint_answer(
        &ep("rt-off"),
        ATT,
        ok(text("a red square")),
        retain_meta(json!([{"index": 0, "text": "SECRET-RT-OFF"}])),
    );
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-off", json!({}))], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-off", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none(), "the hook's injected answer still reaches the turn");
    assert_eq!(bindings(&w.pool).await, vec![(0, None)]);
    let lines = log_lines(&log, "rt-off");
    assert!(!lines.is_empty(), "the capture must hold a line for rt-off, or the absence check is vacuous");
    // debug, not warn: an unopted value is not a malformed one
    assert!(lines.iter().all(|l| !l.contains("WARN") && !l.contains("retained text stored")), "{lines:?}");
}

#[tokio::test]
async fn malformed_retain_entries_are_ignored_with_a_warn_and_good_ones_stored() {
    let log = shared_log_buf();
    let fake = peek_cap()
        .with_endpoint_answer(
            &ep("rt-mal"),
            ATT,
            ok(text("caption")),
            retain_meta(json!([
                {"index": 0, "text": "SECRET-MAL good"},
                "SECRET-MAL not an object",
                {"index": "0", "text": "SECRET-MAL bad index"},
                {"index": 9, "text": "SECRET-MAL not received"},
                {"index": 0, "text": 5},
                {"index": 0, "text": "SECRET-MAL duplicate"}
            ])),
        )
        .with_endpoint_answer(&ep("rt-arr"), ATT, ok(text("caption")), retain_meta(json!("SECRET-MAL not an array")));
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-mal", opted_in()), cap("rt-arr", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-mal", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none());
    assert_eq!(bindings(&w.pool).await, vec![(0, Some(json!([{"by": "rt-mal", "text": "SECRET-MAL good"}])))], "only the good entry of rt-mal; nothing of rt-arr");
    let mal = log_lines(&log, "rt-mal");
    for reason in ["not_an_object", "bad_index", "index_not_received", "bad_text", "duplicate_index"] {
        assert!(mal.iter().any(|l| l.contains("WARN") && l.contains(reason)), "{reason}: {mal:?}");
    }
    assert!(log_lines(&log, "rt-arr").iter().any(|l| l.contains("WARN") && l.contains("not an array")));
    let all = String::from_utf8_lossy(&log.lock().unwrap()).to_string();
    assert!(!all.contains("SECRET-MAL"), "no log line carries retained or rejected text");
}

#[tokio::test]
async fn a_hook_that_retains_for_an_unreceived_index_stores_nothing_for_it() {
    let fake = peek_cap().with_endpoint_answer(&ep("rt-idx"), ATT, ok(text("caption")), retain_meta(json!([{"index": 3, "text": "nowhere"}])));
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-idx", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-idx", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none());
    assert_eq!(bindings(&w.pool).await, vec![(0, None)]);
}

/// The shared refusal probe: the turn was refused (`expected_error`), nothing reached the history, and nothing is logged as stored.
/// `log_lines` must be non-empty for the test's capability (the hook ran and logged), so the absence check cannot pass on an empty capture.
async fn assert_refused_and_nothing_stored(w: &W, log: &Arc<Mutex<Vec<u8>>>, who: &str) {
    assert_eq!((user_rows(&w.pool).await, bindings(&w.pool).await), (0, vec![]), "no user row, no binding, no text");
    let lines = log_lines(log, who);
    assert!(!lines.is_empty(), "the capture must hold a line for {who} (the turn ran), or the absence check below is vacuous");
    assert!(lines.iter().all(|l| !l.contains("retained text stored")), "{who}: {lines:?}");
    // the whole buffer, not only this capability's lines: the text must be nowhere
    let all = String::from_utf8_lossy(&log.lock().unwrap()).to_string();
    assert!(!all.contains("SECRET-REFUSED"), "the retained text is in no log line");
}

fn refused_retain() -> Option<Value> {
    retain_meta(json!([{"index": 0, "text": "SECRET-REFUSED"}]))
}

#[tokio::test]
async fn a_closed_on_attachment_that_errors_after_retaining_stores_nothing() {
    let log = shared_log_buf();
    let failing = CallResult { content: text("boom"), is_error: true, structured_content: None };
    let fake = peek_cap().with_endpoint_answer(&ep("rt-fail"), ATT, failing, refused_retain());
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-fail", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-fail", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_some(), "the turn failed closed");
    assert_refused_and_nothing_stored(&w, &log, "rt-fail").await;
}

#[tokio::test]
async fn an_uncovered_large_item_stores_nothing() {
    let log = shared_log_buf();
    // empty content, retained text only: the item is not covered
    let fake = peek_cap().with_endpoint_answer(&ep("rt-large"), ATT, ok(json!([])), refused_retain());
    let large = json!({ATT: {"retain": true, "by_handle": true, "mime": ["application/pdf"]}});
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-large", large)], fake).await;
    sqlx::query("UPDATE capability_manifest SET uses = $2 WHERE name = $1")
        .bind("rt-large")
        .bind(json!({"llm": false, "capabilities": [], "attachments": true}))
        .execute(&w.pool)
        .await
        .unwrap();
    let a = store_blob(&w.pool, "application/pdf", &large_body(1), "big.pdf").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert_eq!(w.sink.last_end().error.as_deref(), Some(kubeclaw_coordinator::turn::AttachmentTooLargeUnhandled.to_string().as_str()));
    assert_refused_and_nothing_stored(&w, &log, "rt-large").await;
}

#[tokio::test]
async fn uncovered_audio_stores_nothing() {
    let log = shared_log_buf();
    // audio nobody transcribed (empty content, retained text only)
    let fake = peek_cap().with_endpoint_answer(&ep("rt-audio"), ATT, ok(json!([])), refused_retain());
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-audio", opted_in())], fake).await;
    let a = store_blob(&w.pool, "audio/wav", b"RIFF-wav", "memo.wav").await;
    say(&w, "c1", "listen", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_some());
    assert_refused_and_nothing_stored(&w, &log, "rt-audio").await;
}

#[tokio::test]
async fn a_guard_deny_after_retaining_stores_nothing() {
    let log = shared_log_buf();
    // rt-gret retains for the image; rt-guard (a separate on_turn_pre capability) then denies the turn, after retained_for_row ran
    let fake = peek_cap()
        .with_endpoint_answer(&ep("rt-gret"), ATT, ok(text("caption")), refused_retain())
        .with_endpoint_answer(&ep("rt-guard"), "kubeclaw.on_turn_pre", ok(json!([])), Some(json!({"kubeclaw/verdict": "deny"})));
    let guard = Cap { name: "rt-guard", hooks: &["kubeclaw.on_turn_pre"], hook_config: json!({}) };
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-gret", opted_in()), guard], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-gret", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_some(), "the guard denied the turn");
    assert_refused_and_nothing_stored(&w, &log, "rt-gret").await;
}

#[tokio::test]
async fn covered_audio_stores_the_text_control_for_the_audio_refusal() {
    // positive control for the refusal tests: the same shape with a covering answer stores
    let fake = peek_cap().with_endpoint_answer(&ep("rt-covered"), ATT, ok(text("transcript")), refused_retain());
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-covered", opted_in())], fake).await;
    let a = store_blob(&w.pool, "audio/wav", b"RIFF-wav-c", "memo.wav").await;
    say(&w, "c1", "listen", vec![a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none());
    let stored = bindings(&w.pool).await;
    assert_eq!(stored.len(), 1);
    assert!(stored[0].1.is_some(), "control: a covered turn stores the text");
}

#[tokio::test]
async fn two_capabilities_retaining_one_item_store_two_parts_in_name_order() {
    let fake = peek_cap()
        .with_endpoint_answer(&ep("rt-beta"), ATT, ok(text("b")), retain_meta(json!([{"index": 0, "text": "from beta"}])))
        .with_endpoint_answer(&ep("rt-alpha"), ATT, ok(text("a")), retain_meta(json!([{"index": 0, "text": "from alpha"}])));
    // registered beta first: the order is by name, not registration
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-beta", opted_in()), cap("rt-alpha", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-two", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    assert_eq!(
        bindings(&w.pool).await,
        vec![(0, Some(json!([{"by": "rt-alpha", "text": "from alpha"}, {"by": "rt-beta", "text": "from beta"}])))]
    );
}

#[tokio::test]
async fn a_text_over_the_cap_is_stored_cut_with_the_marker() {
    let log = shared_log_buf();
    let fake = peek_cap().with_endpoint_answer(&ep("rt-big"), ATT, ok(text("caption")), retain_meta(json!([{"index": 0, "text": "r".repeat(40_000)}])));
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-big", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-big", "photo.png").await;
    say(&w, "c1", "look", vec![a]).await.unwrap();
    let stored = bindings(&w.pool).await;
    let parts = stored[0].1.as_ref().expect("stored").as_array().unwrap().clone();
    assert_eq!(parts.len(), 1);
    let stored_text = parts[0]["text"].as_str().unwrap();
    assert_eq!(stored_text, format!("{}\n[… 16000 chars not retained …]", "r".repeat(24_000)));
    let lines = log_lines(&log, "rt-big");
    assert!(
        lines.iter().any(|l| l.contains("WARN") && l.contains("retained text cut") && l.contains("chars_not_retained=16000")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|l| !l.contains(&"r".repeat(50))), "the text is never logged");
}

#[tokio::test]
async fn the_retained_ord_is_the_attachments_position_when_a_blob_is_sent_twice() {
    // two references to one blob: the hook gets descriptors 0 and 1; retaining for index 1 only binds ord 1
    let fake = peek_cap().with_endpoint_answer(&ep("rt-dup"), ATT, ok(text("c")), retain_meta(json!([{"index": 1, "text": "second copy"}])));
    let w = world(FakeLlm::scripted(vec![done()]), &[cap("rt-dup", opted_in())], fake).await;
    let a = store_blob(&w.pool, "image/png", b"\x89PNG\r\n\x1a\n-rt-dup", "photo.png").await;
    say(&w, "c1", "twice", vec![a.clone(), a]).await.unwrap();
    assert!(w.sink.last_end().error.is_none());
    assert_eq!(
        bindings(&w.pool).await,
        vec![(0, None), (1, Some(json!([{"by": "rt-dup", "text": "second copy"}])))]
    );
}

// ======================================================================= read path

use common::{result_block, tool_call};
use kubeclaw_coordinator::llm::{CompletionRequest, StreamEvent};
use kubeclaw_coordinator::turn::attachment_tools::{cannot_read_text, NO_RETAINED_TEXT, TOO_LARGE_TEXT, TOO_LARGE_TO_READ_TEXT};
use kubeclaw_store::attachment::{RetainedPart, RetainedText};

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
/// The read-path capabilities: names that are neither a prefix nor a suffix of any `rt-` name above, so `log_lines` cannot confuse them.
const EX: &str = "rd-ex";
const GD: &str = "rd-gd";

fn handle(sha: &str) -> String {
    kubeclaw_store::attachment_handle::handle_for(sha)
}

/// A user row in `conv_ref` that carries `bytes` as one attachment, with `retained` parts for it (none when empty). Returns the sha256.
async fn seed(w: &W, conv_ref: &str, mime: &str, bytes: &[u8], name: &str, retained: &[(&str, &str)]) -> String {
    let a = store_blob(&w.pool, mime, bytes, name).await;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, conv_ref).await.unwrap();
    let content = json!([
        {"type": "text", "text": "sending"},
        {"type": "kubeclaw_attachment", "sha256": a.sha256, "mime": mime, "size": bytes.len(), "name": name}
    ]);
    let rt: Vec<RetainedText> = if retained.is_empty() {
        vec![]
    } else {
        vec![RetainedText {
            ord: 0,
            parts: retained.iter().map(|(by, t)| RetainedPart { by: by.to_string(), text: t.to_string() }).collect(),
        }]
    };
    kubeclaw_store::conversation::append_user_row(
        &w.pool,
        kubeclaw_store::conversation::NewUserRow {
            conversation: conv,
            instance: CHAN,
            conversation_ref: conv_ref,
            content: &content,
            attachment_shas: &[a.sha256.clone()],
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: None,
            retained: &rt,
        },
    )
    .await
    .unwrap();
    a.sha256
}

/// alice on `CHAN`, capability `EX` registered, declaring `on_attachment` and opted in to `retain`.
async fn read_world() -> W {
    world(FakeLlm::scripted(vec![done()]), &[cap(EX, opted_in())], peek_cap()).await
}

/// One more turn over the same database as `principal`: a new model script, the same capabilities and built-ins.
async fn turn_as(w: &W, principal: PrincipalId, llm: FakeLlm, conv: &str, msg: &str) -> Arc<FakeLlm> {
    let llm = Arc::new(llm);
    let mut d = rich_deps(w.pool.clone(), llm.clone(), w.fake.clone(), w.sink.clone());
    d.builtins = w.deps.builtins.clone();
    run_turn(&d, turn_ctx(&w.pool, principal, CHAN, conv).await, Some(msg.to_string()), vec![]).await.unwrap();
    llm
}
async fn turn(w: &W, llm: FakeLlm, conv: &str, msg: &str) -> Arc<FakeLlm> {
    turn_as(w, w.alice, llm, conv, msg).await
}

fn read_call(id: &str, handle: &str, text: bool) -> Vec<StreamEvent> {
    let args = if text { json!({"handle": handle, "text": true}) } else { json!({"handle": handle}) };
    tool_call(id, "kubeclaw/read_attachment", args)
}
fn result_text(req: &CompletionRequest, id: &str) -> String {
    let c = &result_block(req, id)["content"];
    match c.as_str() {
        Some(s) => s.to_string(),
        None => c[0]["text"].as_str().unwrap_or_default().to_string(),
    }
}
fn result_json(req: &CompletionRequest, id: &str) -> Value {
    serde_json::from_str(&result_text(req, id)).unwrap_or(Value::Null)
}
fn is_error(req: &CompletionRequest, id: &str) -> bool {
    result_block(req, id)["is_error"].as_bool().unwrap_or(false)
}
fn wire(req: &CompletionRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}
/// The one refusal assertion: result `id` is an error whose text is exactly `expected`.
fn assert_refused(req: &CompletionRequest, id: &str, expected: &str) {
    assert!(is_error(req, id), "{id}: not an error: {}", result_text(req, id));
    assert_eq!(result_text(req, id), expected, "{id}");
}
fn assert_retained(req: &CompletionRequest, id: &str, original: &str, text: &str) {
    assert!(!is_error(req, id), "{id}: {}", result_text(req, id));
    let got = result_json(req, id);
    assert_eq!((got["status"].as_str(), got["original"].as_str()), (Some("retained_text"), Some(original)), "{id}: {got}");
    assert_eq!(got["text"], format!("[retained by {EX}]\n{text}"), "{id}");
}
async fn tool_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool' ORDER BY id").fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn read_attachment_returns_retained_text_for_a_large_item_and_the_control_is_still_refused() {
    let w = read_world().await;
    let big = seed(&w, "room", "application/pdf", &large_body(1), "big.pdf", &[(EX, "LARGE-ITEM-TEXT")]).await;
    let plain = seed(&w, "room", "application/pdf", &large_body(2), "plain.pdf", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("r1", &handle(&big), false), read_call("r2", &handle(&plain), false), done()]).with_documents(), "room", "read both").await;
    let reqs = llm.requests();
    assert_retained(&reqs[2], "r1", "too_large", "LARGE-ITEM-TEXT");
    let got = result_json(&reqs[2], "r1");
    assert_eq!(got["retained_by"], json!([EX]));
    assert_eq!((got["name"].as_str(), got["mime"].as_str(), got["size"].as_u64()), (Some("big.pdf"), Some("application/pdf"), Some(large_body(1).len() as u64)));
    assert_eq!(got["handle"], handle(&big));
    // control: a large item with no retained text is still refused by size
    assert_refused(&reqs[2], "r2", TOO_LARGE_TO_READ_TEXT);
    // the result is stored verbatim as an ordinary tool row (no relabelling to "read in an earlier step")
    let rows = tool_rows(&w.pool).await;
    assert!(rows[0].contains("retained_text") && rows[0].contains("LARGE-ITEM-TEXT") && !rows[0].contains("read in an earlier step"), "{}", rows[0]);
}

#[tokio::test]
async fn read_attachment_returns_retained_text_for_an_unreadable_mime_and_the_control_gets_cannot_read() {
    let w = read_world().await;
    let with_text = seed(&w, "room", DOCX, b"PK-docx-one", "memo.docx", &[(EX, "DOCX-TEXT")]).await;
    let without = seed(&w, "room", DOCX, b"PK-docx-two", "other.docx", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("r1", &handle(&with_text), false), read_call("r2", &handle(&without), false), done()]).with_documents(), "room", "read").await;
    let reqs = llm.requests();
    assert_retained(&reqs[2], "r1", "unreadable", "DOCX-TEXT");
    assert_refused(&reqs[2], "r2", &cannot_read_text(DOCX));
}

#[tokio::test]
async fn text_true_reports_original_available_whatever_the_items_size_or_type() {
    let w = read_world().await;
    let big = seed(&w, "room", "application/pdf", &large_body(3), "big.pdf", &[(EX, "BIG")]).await;
    let docx = seed(&w, "room", DOCX, b"PK-docx", "memo.docx", &[(EX, "DOCX")]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("r1", &handle(&big), true), read_call("r2", &handle(&docx), true), done()]).with_documents(), "room", "read").await;
    let reqs = llm.requests();
    assert_retained(&reqs[2], "r1", "available", "BIG");
    assert_retained(&reqs[2], "r2", "available", "DOCX");
}

#[tokio::test]
async fn text_true_returns_the_text_of_a_small_readable_item_and_without_it_the_file_still_attaches() {
    // the guard shows what the result JSON says: the model itself only ever sees the label of an attached read
    let w = guard_world(None, None).await;
    let sha = seed(&w, "room", "application/pdf", b"%PDF-1.7 small readable", "report.pdf", &[(EX, "SMALL-TEXT")]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("t1", &handle(&sha), true), read_call("a1", &handle(&sha), false), done()]).with_documents(), "room", "read").await;
    let reqs = llm.requests();
    // text: true -> the text, and NO document is staged for it
    assert_retained(&reqs[1], "t1", "available", "SMALL-TEXT");
    assert!(!wire(&reqs[1]).contains("kubeclaw_document"), "a text read stages no media");
    // bytes-first: the same item without text: true attaches as today, and says text is available
    assert!(!is_error(&reqs[2], "a1") && result_text(&reqs[2], "a1").contains("read in an earlier step"));
    // the model sees only the label, so the label carries the hint
    assert!(result_text(&reqs[2], "a1").ends_with(" — retained text available: call again with text: true"), "{}", result_text(&reqs[2], "a1"));
    let saw = guard_saw(&w);
    assert_eq!(saw.len(), 2, "{saw:?}");
    assert!(saw[1].contains("\\\"status\\\":\\\"attached\\\"") && saw[1].contains("retained_text_available\\\":true"), "the attached result says text is available: {}", saw[1]);
    assert!(wire(&reqs[2]).contains("kubeclaw_document"), "the document is nested in the tool result");
    // the stored attached row is the label (retained_text_available is live only), the text row is verbatim
    let rows = tool_rows(&w.pool).await;
    assert!(rows[0].contains("SMALL-TEXT") && rows[1].contains("read in an earlier step") && !rows[1].contains("retained_text_available"), "{rows:?}");
}

#[tokio::test]
async fn text_true_with_nothing_retained_is_the_fixed_error_not_the_bytes() {
    let w = guard_world(None, None).await;
    let sha = seed(&w, "room", "application/pdf", b"%PDF-1.7 no text", "report.pdf", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("t1", &handle(&sha), true), read_call("a1", &handle(&sha), false), done()]).with_documents(), "room", "read").await;
    let reqs = llm.requests();
    assert_refused(&reqs[1], "t1", NO_RETAINED_TEXT);
    assert!(!wire(&reqs[1]).contains("kubeclaw_document"), "an explicit text request never falls through to the bytes");
    // control: the same item without text: true does attach, so the probe above can see a document
    assert!(!is_error(&reqs[2], "a1") && result_text(&reqs[2], "a1").contains("read in an earlier step"));
    assert!(!result_text(&reqs[2], "a1").contains("retained text available"), "control: no hint when nothing is retained");
    assert!(wire(&reqs[2]).contains("kubeclaw_document"));
    // and with nothing retained the attached result does not claim text is available (same guard as the positive test above)
    let saw = guard_saw(&w);
    assert!(saw.len() == 2 && saw[1].contains("attached") && !saw[1].contains("retained_text_available"), "{saw:?}");
}

#[tokio::test]
async fn text_true_on_a_too_large_item_with_nothing_retained_is_the_fixed_error_never_the_size_refusal_or_bytes() {
    let w = read_world().await;
    let sha = seed(&w, "room", "application/pdf", &large_body(10), "big.pdf", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("t1", &handle(&sha), true), done()]).with_documents(), "room", "read").await;
    assert_refused(&llm.requests()[1], "t1", NO_RETAINED_TEXT);
}

#[tokio::test]
async fn the_newest_binding_without_text_still_serves_the_older_text() {
    let w = read_world().await;
    let body = large_body(4);
    let sha = seed(&w, "room", "application/pdf", &body, "old.pdf", &[(EX, "FROM-THE-FIRST-SEND")]).await;
    seed(&w, "room", "application/pdf", &body, "new.pdf", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("r1", &handle(&sha), false), done()]).with_documents(), "room", "read").await;
    let got = result_json(&llm.requests()[1], "r1");
    assert_eq!(got["name"], "new.pdf", "name and size come from the newest binding");
    assert_eq!(got["text"], format!("[retained by {EX}]\nFROM-THE-FIRST-SEND"), "the text from the older one");
}

/// Reads `handle` plainly and with `text: true`, and lists, in one turn tagged `tag`: (plain result text, text:true result text, list).
async fn probe(w: &W, tag: &str, handle: &str) -> (String, String, Value) {
    let llm = turn(
        w,
        FakeLlm::scripted(vec![
            read_call(&format!("{tag}-r"), handle, false),
            read_call(&format!("{tag}-t"), handle, true),
            tool_call(&format!("{tag}-l"), "kubeclaw/list_attachments", json!({})),
            done(),
        ])
        .with_documents(),
        "room",
        "probe",
    )
    .await;
    let reqs = llm.requests();
    let last = reqs.last().unwrap();
    (result_text(last, &format!("{tag}-r")), result_text(last, &format!("{tag}-t")), result_json(last, &format!("{tag}-l")))
}

fn listed_retained(list: &Value, handle: &str) -> Option<bool> {
    list["attachments"].as_array()?.iter().find(|a| a["handle"] == handle)?["retained"].as_bool()
}

fn assert_visible(h: &str, (plain, texted, list): &(String, String, Value)) {
    assert_eq!(serde_json::from_str::<Value>(plain).unwrap()["status"], "retained_text", "{plain}");
    assert_eq!(serde_json::from_str::<Value>(texted).unwrap()["original"], "available", "{texted}");
    assert_eq!(listed_retained(list, h), Some(true), "{list}");
}
fn assert_hidden(h: &str, (plain, texted, list): &(String, String, Value)) {
    assert_eq!(plain, TOO_LARGE_TO_READ_TEXT, "back to the size refusal");
    assert_eq!(texted, NO_RETAINED_TEXT);
    assert_eq!(listed_retained(list, h), Some(false), "the key is always present, false: {list}");
}

/// A world with one large item retained by `EX` (control: visible before any revocation).
async fn revocable(seed_byte: u8) -> (W, String) {
    let w = read_world().await;
    let sha = seed(&w, "room", "application/pdf", &large_body(seed_byte), "big.pdf", &[(EX, "REVOCABLE-TEXT")]).await;
    let h = handle(&sha);
    assert_visible(&h, &probe(&w, "ctl", &h).await);
    (w, h)
}

#[tokio::test]
async fn a_de_opted_capability_is_hidden_from_read_and_list() {
    let (w, h) = revocable(5).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = '{}'::jsonb WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    assert_hidden(&h, &probe(&w, "p1", &h).await);
}

#[tokio::test]
async fn re_opting_in_restores_the_text_because_the_rows_were_never_touched() {
    let (w, h) = revocable(6).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = '{}'::jsonb WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    assert_hidden(&h, &probe(&w, "p1", &h).await);
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1").bind(EX).bind(opted_in()).execute(&w.pool).await.unwrap();
    assert_visible(&h, &probe(&w, "p2", &h).await);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_attachment WHERE retained IS NOT NULL").fetch_one(&w.pool).await.unwrap(), 1, "nothing was deleted");
}

#[tokio::test]
async fn a_capability_that_no_longer_declares_on_attachment_is_hidden() {
    let (w, h) = revocable(7).await;
    sqlx::query("UPDATE capability_manifest SET hooks = '{}' WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    assert_hidden(&h, &probe(&w, "p1", &h).await);
    // control: declaring it again (still opted in) shows the text again
    sqlx::query("UPDATE capability_manifest SET hooks = ARRAY['kubeclaw.on_attachment'] WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    assert_visible(&h, &probe(&w, "p2", &h).await);
}

#[tokio::test]
async fn a_removed_capability_is_hidden() {
    let (w, h) = revocable(8).await;
    sqlx::query("DELETE FROM capability_manifest WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    assert_hidden(&h, &probe(&w, "p1", &h).await);
}

#[tokio::test]
async fn revocation_does_not_scrub_history() {
    let w = read_world().await;
    let sha = seed(&w, "room", "application/pdf", &large_body(6), "big.pdf", &[(EX, "HISTORY-TEXT")]).await;
    turn(&w, FakeLlm::scripted(vec![read_call("h1", &handle(&sha), false), done()]).with_documents(), "room", "read it").await;
    sqlx::query("UPDATE capability_manifest SET hook_config = '{}'::jsonb WHERE name = $1").bind(EX).execute(&w.pool).await.unwrap();
    // the persisted retained_text row is ordinary history: a later turn still sees it, though a new read would now be refused
    let later = turn(&w, FakeLlm::scripted(vec![done()]), "room", "thanks").await;
    assert!(wire(&later.requests()[0]).contains("HISTORY-TEXT"), "text already read stays in the conversation (D21)");
    let (p, _t, _l) = probe(&w, "gone", &handle(&sha)).await;
    assert_eq!(p, TOO_LARGE_TO_READ_TEXT, "control: the revocation did take effect for new reads");
}

#[tokio::test]
async fn the_fifth_read_is_refused_and_text_reads_share_the_counter() {
    let w = read_world().await;
    let big = seed(&w, "room", "application/pdf", &large_body(7), "big.pdf", &[(EX, "COUNTED")]).await;
    let png = seed(&w, "room", "image/png", b"\x89PNG\r\n\x1a\n-counted", "p.png", &[]).await;
    let (hb, hp) = (handle(&big), handle(&png));
    let llm = turn(
        &w,
        FakeLlm::scripted(vec![
            read_call("t1", &hb, true),
            read_call("t2", &hb, true),
            read_call("i1", &hp, false),
            read_call("i2", &hp, false),
            read_call("t3", &hb, true), // the fifth read, text kind
            read_call("i3", &hp, false), // and a sixth, media kind
            done(),
        ])
        .with_documents(),
        "room",
        "count",
    )
    .await;
    let last = llm.requests().pop().unwrap();
    for id in ["t1", "t2"] {
        assert_retained(&last, id, "available", "COUNTED");
    }
    for id in ["i1", "i2"] {
        assert!(!is_error(&last, id), "{id}: the image reads fit in what is left of the four");
    }
    for id in ["t3", "i3"] {
        assert_refused(&last, id, TOO_LARGE_TEXT);
    }
}

/// A world with the guard capability `GD` (include_content) answering with `verdict` and `replacement`.
async fn guard_world(verdict: Option<Value>, replacement: Option<&str>) -> W {
    let guard = Cap { name: GD, hooks: &["kubeclaw.on_tool_result"], hook_config: json!({"kubeclaw.on_tool_result": {"include_content": true}}) };
    let content = replacement.map(text).unwrap_or_else(|| json!([]));
    let fake = peek_cap().with_endpoint_answer(&ep(GD), "kubeclaw.on_tool_result", ok(content), verdict);
    world(FakeLlm::scripted(vec![done()]), &[cap(EX, opted_in()), guard], fake).await
}
/// What the guard `GD` was shown for each call, in order (the `content` of the result under review).
fn guard_saw(w: &W) -> Vec<String> {
    w.fake.arguments().into_iter().filter(|(e, _)| e == &ep(GD)).map(|(_, a)| a.to_string()).collect()
}
/// `guard_world` plus a retained large item.
async fn guarded(verdict: Option<Value>, replacement: Option<&str>) -> (W, String) {
    let w = guard_world(verdict, replacement).await;
    let sha = seed(&w, "room", "application/pdf", &large_body(8), "big.pdf", &[(EX, "GUARD-SEES-THIS")]).await;
    (w, handle(&sha))
}

#[tokio::test]
async fn a_retained_text_result_reaches_on_tool_result_guards_as_text_and_a_pass_leaves_it_alone() {
    let (w, h) = guarded(None, None).await;
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("g1", &h, false), done()]).with_documents(), "room", "read").await;
    assert_retained(&llm.requests()[1], "g1", "too_large", "GUARD-SEES-THIS");
    let seen: Vec<String> = w.fake.arguments().into_iter().filter(|(e, _)| e == &ep(GD)).map(|(_, a)| a.to_string()).collect();
    assert!(seen.iter().any(|a| a.contains("GUARD-SEES-THIS")), "an include_content guard receives the retained text: {seen:?}");
}

#[tokio::test]
async fn a_guard_replacement_is_what_is_stored_and_does_not_refund_the_read_slot() {
    let (w, h) = guarded(Some(json!({"kubeclaw/verdict": "replace"})), Some("GUARD-REPLACEMENT")).await;
    let reads: Vec<_> = (1..=5).map(|i| read_call(&format!("g{i}"), &h, false)).collect();
    let mut script: Vec<Vec<StreamEvent>> = reads;
    script.push(done());
    let llm = turn(&w, FakeLlm::scripted(script).with_documents(), "room", "read five times").await;
    let last = llm.requests().pop().unwrap();
    for i in 1..=5 {
        assert_eq!(result_text(&last, &format!("g{i}")), "GUARD-REPLACEMENT", "the model sees the replacement for g{i}");
    }
    // stored rows: the replacement, never the retained text
    let rows = tool_rows(&w.pool).await.join("\n");
    assert!(rows.contains("GUARD-REPLACEMENT") && !rows.contains("GUARD-SEES-THIS"), "{rows}");
    // the slot is not refunded: the guard saw four retained_text results, then the fifth read's refusal (not a fifth retained_text)
    let seen: Vec<String> = w.fake.arguments().into_iter().filter(|(e, _)| e == &ep(GD)).map(|(_, a)| a.to_string()).collect();
    assert_eq!(seen.len(), 5, "{seen:?}");
    assert_eq!(seen.iter().filter(|a| a.contains("GUARD-SEES-THIS")).count(), 4, "{seen:?}");
    assert!(seen[4].contains(TOO_LARGE_TEXT), "the fifth read was refused: {}", seen[4]);
}

#[tokio::test]
async fn list_attachments_reports_retained_per_item() {
    let w = read_world().await;
    let with = seed(&w, "room", "application/pdf", b"%PDF-with", "with.pdf", &[(EX, "T")]).await;
    let without = seed(&w, "room", "application/pdf", b"%PDF-without", "without.pdf", &[]).await;
    let llm = turn(&w, FakeLlm::scripted(vec![tool_call("l1", "kubeclaw/list_attachments", json!({})), done()]), "room", "list").await;
    let list = result_json(&llm.requests()[1], "l1");
    assert_eq!(listed_retained(&list, &handle(&with)), Some(true));
    assert_eq!(listed_retained(&list, &handle(&without)), Some(false), "an item with no text reads false, the key is present");
}

#[tokio::test]
async fn reads_in_a_group_conversation_return_another_participants_retained_text() {
    let w = read_world().await;
    let sha = seed(&w, "room", "application/pdf", &large_body(9), "alices.pdf", &[(EX, "ALICES-DERIVED-TEXT")]).await;
    let bob = insert_user(&w.pool, "bob").await;
    for res in ["tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"] {
        grant_both(&w.pool, &bob, CHAN, res).await;
    }
    let llm = turn_as(&w, bob, FakeLlm::scripted(vec![read_call("b1", &handle(&sha), false), done()]).with_documents(), "room", "bob reads").await;
    assert_retained(&llm.requests()[1], "b1", "too_large", "ALICES-DERIVED-TEXT");
}

#[tokio::test]
async fn a_failed_retained_lookup_does_not_fail_a_bytes_read_but_does_fail_a_text_read() {
    let w = read_world().await;
    let sha = seed(&w, "room", "application/pdf", b"%PDF-1.7 degrade", "report.pdf", &[(EX, "TEXT")]).await;
    let h = handle(&sha);
    // make only the retained-text lookup fail: the bindings, blobs and manifests stay readable
    sqlx::query("ALTER TABLE message_attachment RENAME COLUMN retained TO retained_gone").execute(&w.pool).await.unwrap();
    let llm = turn(&w, FakeLlm::scripted(vec![read_call("b1", &h, false), read_call("t1", &h, true), done()]).with_documents(), "room", "read").await;
    let reqs = llm.requests();
    assert!(!is_error(&reqs[1], "b1") && result_text(&reqs[1], "b1").contains("read in an earlier step"), "{}", result_text(&reqs[1], "b1"));
    assert!(!result_text(&reqs[1], "b1").contains("retained text available"), "degraded: no hint");
    assert!(wire(&reqs[1]).contains("kubeclaw_document"), "the file still attaches");
    // the text path must not turn the failure into 'no text'
    let t = result_text(&reqs[2], "t1");
    assert!(t != NO_RETAINED_TEXT, "a load failure is never reported as 'no text': {t}");
}

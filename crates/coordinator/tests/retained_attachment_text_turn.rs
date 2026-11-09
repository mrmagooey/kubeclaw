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
    CallResult { content, is_error: false }
}
fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
fn retain_meta(entries: Value) -> Option<Value> {
    Some(json!({"kubeclaw/retain": entries}))
}
fn peek_cap() -> FakeCapability {
    FakeCapability::new(
        vec![McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}) }],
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
    let failing = CallResult { content: text("boom"), is_error: true };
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

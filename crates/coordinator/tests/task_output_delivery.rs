//! Delivery of a task's finished output (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.7): the model sees a header and a
//! 16 000-character preview, the user gets the whole file as an attachment ref on the follow-up's End, and the blob is bound to the
//! conversation in the same transaction as the flip. Real Postgres, scripted LLM, `RecordingSink`; nothing sleeps.
mod common;

use common::*;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::{self, BackgroundJobs};
use kubeclaw_coordinator::task::background_text::OUTPUT_RESULT_TEXT;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::{sweep, task_tick_and_wait};
use kubeclaw_coordinator::{CallResult, FakeCapability, TurnDeps};
use kubeclaw_store::attachment_handle;
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, DeliveryStatus, TaskRow};
use kubeclaw_store::task_output::{self as out, FinishOutcome};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const HANG: Duration = Duration::from_secs(60);
const RES: &str = "kubeclaw.on_tool_result";

struct D {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    sink: Arc<RecordingSink>,
    conv: ConversationId,
}

fn replies(n: usize) -> Vec<Vec<StreamEvent>> {
    (0..n)
        .map(|i| vec![StreamEvent::TextDelta(format!("reply {i}")), StreamEvent::End { stop_reason: "end_turn".into() }])
        .collect()
}

fn deps_for(pool: &PgPool, llm: Arc<FakeLlm>, sink: Arc<RecordingSink>, cap: Arc<FakeCapability>) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), llm, cap, sink);
    deps.background = Arc::new(BackgroundJobs::new(kubeclaw_coordinator::config::BackgroundConfig::default()));
    Arc::new(deps)
}

async fn world(n: usize) -> D {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    let llm = Arc::new(FakeLlm::scripted(replies(n)));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_for(&pool, llm.clone(), sink.clone(), Arc::new(FakeCapability::new(vec![], HashMap::new())));
    D { pool, _g: g, principal: t.principal, deps, llm, sink, conv: t.conv }
}

/// Deterministic text of exactly `n` bytes: numbered 16-byte lines (all ASCII, so any cut is valid UTF-8).
fn text_of(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut i = 0u64;
    while out.len() < n {
        out.extend_from_slice(format!("{i:015}\n").as_bytes());
        i += 1;
    }
    out.truncate(n);
    out
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// A running job row that has uploaded and FINISHED `bytes`, then ended with `result` through the real `finish_with`.
async fn ended_job(d: &D, bytes: Option<&[u8]>, result: JobResult) -> TaskRow {
    let row = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    if let Some(bytes) = bytes {
        let mut off = 0usize;
        while off < bytes.len() {
            let end = (off + out::OUTPUT_CHUNK_MAX_BYTES).min(bytes.len());
            out::stage_chunk(&d.pool, row.id, off as i64, &bytes[off..end], 64 * 1024 * 1024).await.unwrap();
            off = end;
        }
        assert!(matches!(out::finish_output(&d.pool, row.id).await.unwrap(), FinishOutcome::Finished { .. }));
    }
    assert!(background::finish_with(&d.pool, &row, result, &[]).await);
    row
}

fn ok_json(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

async fn tick(d: &D) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(&d.deps)).await.expect("a tick must not hang")
}

fn model_text(d: &D, row: &TaskRow) -> String {
    result_text(&d.llm.requests()[0], &format!("toolu_task_{}", row.id.0.simple()))
}

async fn columns(d: &D, row: &TaskRow) -> (Option<String>, Option<i64>, i64) {
    sqlx::query_as("SELECT output_sha256, output_size, output_staged FROM task WHERE id = $1")
        .bind(row.id.0)
        .fetch_one(&d.pool)
        .await
        .unwrap()
}

async fn bound_count(d: &D) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message_attachment").fetch_one(&d.pool).await.unwrap()
}

#[tokio::test]
async fn the_preview_of_a_20_mib_output_is_exactly_16000_characters_and_the_whole_file_is_bound_and_sent() {
    let d = world(1).await;
    let bytes = text_of(20 * 1024 * 1024);
    let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
    let want_sha = sha(&bytes);
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &row);
    let handle = attachment_handle::handle_for(&want_sha);
    let lead = format!("output attached as {handle} (20971520 bytes, text/plain); first 16000 characters follow:\n");
    let at = text.find(&lead).unwrap_or_else(|| panic!("no output block in {}", &text[..text.len().min(400)]));
    let preview = &text[at + lead.len()..at + lead.len() + 16_000];
    assert_eq!(preview.as_bytes(), &bytes[..16_000], "exactly the first 16 000 characters, never more");
    assert!(text[at + lead.len() + 16_000..].starts_with("\nscan finished"), "then the result text");
    assert!(text.len() < 17_000 + 600, "the model never sees the file: {} bytes of text", text.len());
    // the End carries ONE ref, by reference, first
    let end = d.sink.last_end();
    assert_eq!(end.rich.attachments.len(), 1, "{:?}", end.rich.attachments);
    let a = &end.rich.attachments[0];
    assert_eq!(
        (a.uri.as_str(), a.name.as_str(), a.mime.as_str(), a.size, a.sha256.as_str()),
        (format!("blob:sha256:{want_sha}").as_str(), "output.txt", "text/plain", 20 * 1024 * 1024, want_sha.as_str())
    );
    // bound to the synthetic ASSISTANT message in the flip's transaction; columns cleared; delivered
    let bound: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.role, ma.sha256 FROM message_attachment ma JOIN message m ON m.id = ma.message_id",
    )
    .fetch_all(&d.pool)
    .await
    .unwrap();
    assert_eq!(bound, vec![("assistant".to_string(), want_sha.clone())]);
    assert_eq!(columns(&d, &row).await, (None, None, 0));
    assert_eq!(task::get_task(&d.pool, row.id).await.unwrap().unwrap().delivery, DeliveryStatus::Delivered);
    // the handle resolves in the conversation, with the full bytes
    let got = attachment_handle::resolve(&d.pool, d.conv, &handle).await.unwrap();
    assert_eq!((got.summary.size, sha(&got.bytes)), (20 * 1024 * 1024, want_sha));
    // (c) the next prompt reads message.content: no attachment reference block rode in with the binding
    assert!(!format!("{:?}", d.llm.requests()[0]).contains("kubeclaw_attachment"));
}

#[tokio::test]
async fn the_binding_and_the_handle_do_not_depend_on_what_the_channel_can_show() {
    // P15: `RecordingSink` shows everything, so the End carries the ref; what this test pins is the half the sink never sees: the
    // blob is bound and its handle resolves although no attachment is ever shown. Nothing on the path from `run_followup` to
    // `inject_result` reads `Features`; the sink-side stripping is the unit test `a_task_output_ref_becomes_the_not_shown_note...`
    // in channel/sink.rs and the full path is the e2e test `an_output_for_a_channel_that_shows_no_attachments_is_still_bound...`.
    let d = world(1).await;
    let bytes = text_of(1024 * 1024);
    let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
    tick(&d).await;
    let handle = attachment_handle::handle_for(&sha(&bytes));
    assert!(model_text(&d, &row).contains(&handle), "the model is told the handle");
    assert_eq!(bound_count(&d).await, 1, "bound regardless of the End's contents");
    let got = attachment_handle::resolve(&d.pool, d.conv, &handle).await.unwrap();
    assert_eq!(sha(&got.bytes), sha(&bytes), "and a later tool call can read it");
}

#[tokio::test]
async fn a_precedence_completion_has_no_failure_and_the_replacement_text_follows_the_block() {
    let d = world(1).await;
    let bytes = text_of(9 * 1024 * 1024);
    let row = ended_job(
        &d,
        Some(&bytes),
        JobResult::Error { exit_code: 0, stderr_tail: "tool output too large".into() },
    )
    .await;
    tick(&d).await;
    let text = model_text(&d, &row);
    assert!(text.contains("finished: completed;"), "{}", &text[..200]);
    assert!(text.contains("output attached as att_") && text.ends_with(OUTPUT_RESULT_TEXT), "{}", &text[text.len() - 120..]);
    let end = d.sink.last_end();
    assert!(end.rich.tool_failures.is_empty(), "the Job's log was unusable but its output is the result: no failure");
    assert_eq!(end.rich.attachments.len(), 1);
}

#[tokio::test]
async fn a_failed_task_with_an_output_keeps_the_typed_failure_and_the_failed_label() {
    let d = world(1).await;
    let bytes = text_of(1024 * 1024);
    let row = ended_job(&d, Some(&bytes), JobResult::Error { exit_code: 3, stderr_tail: "boom".into() }).await;
    tick(&d).await;
    let text = model_text(&d, &row);
    assert!(text.contains("finished: failed;") && text.contains("output from a failed run attached as att_"), "{}", &text[..300]);
    assert!(text.ends_with("tool exited 3: boom"));
    let end = d.sink.last_end();
    assert_eq!(end.rich.attachments[0].name, "output-failed.txt");
    let codes: Vec<&str> = end.rich.tool_failures.iter().map(|f| f.code.as_str()).collect();
    assert_eq!(codes, vec!["tool_error"], "gap 2's typed failure rides the same End as the ref (D17)");
}

#[tokio::test]
async fn a_timed_out_task_delivers_the_fixed_text_with_the_output_attached_as_a_failed_run() {
    let d = world(1).await;
    let bytes = text_of(1024 * 1024);
    let row = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    out::stage_chunk(&d.pool, row.id, 0, &bytes, 1 << 30).await.unwrap();
    out::finish_output(&d.pool, row.id).await.unwrap();
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(row.id.0).execute(&d.pool).await.unwrap();
    sweep::sweep(&d.deps).await.unwrap();
    tick(&d).await;
    let text = model_text(&d, &row);
    assert!(text.contains("finished: timed_out;") && text.contains("output from a failed run attached as att_"), "{}", &text[..300]);
    assert!(text.ends_with("the tool did not finish before the task's deadline"));
    let end = d.sink.last_end();
    assert_eq!(end.rich.attachments[0].name, "output-failed.txt");
    assert_eq!(end.rich.tool_failures.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), vec!["tool_timed_out"]);
}

#[tokio::test]
async fn a_cancelled_task_never_delivers_and_the_sweep_clears_its_output() {
    let d = world(1).await;
    let bytes = text_of(4096);
    let row = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    out::stage_chunk(&d.pool, row.id, 0, &bytes, 1 << 30).await.unwrap();
    out::finish_output(&d.pool, row.id).await.unwrap();
    task::admin_cancel_task(&d.pool, row.id, d.principal).await.unwrap();
    assert!(tick(&d).await.is_empty(), "nothing is delivered for a cancelled row");
    assert!(d.sink.ends().is_empty());
    assert_eq!(columns(&d, &row).await.0, None, "cleared by the sweep that runs before delivery");
    // positive control: a completed sibling does deliver in the same conditions
    let ok = ended_job(&d, None, ok_json("fine")).await;
    assert_eq!(tick(&d).await, vec![(ok.id, DeliveryOutcome::Started)]);
}

/// A guard capability `ga` (hook on_tool_result, granted to the owner) answering `answer`; the follow-up turns run on the returned deps.
async fn guarded(d: &D, answer: (CallResult, Option<Value>)) -> Arc<TurnDeps> {
    seed_capability(&d.pool, "ga", "http://ga.test/mcp", &[RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'ga'")
        .bind(json!({ RES: {"include_content": true} }))
        .execute(&d.pool)
        .await
        .unwrap();
    grant_both(&d.pool, &d.principal, "chan-1", "capability:ga").await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer("http://ga.test/mcp", RES, answer.0, answer.1));
    deps_for(&d.pool, d.llm.clone(), d.sink.clone(), cap)
}

#[tokio::test]
async fn a_withheld_or_replaced_verdict_suppresses_the_output_and_clears_the_columns_but_a_notice_still_queues() {
    for verdict in ["deny", "replace"] {
        let d = world(1).await;
        let answer = (
            CallResult { content: json!([{"type": "text", "text": "a safe replacement"}]), is_error: false, structured_content: None },
            Some(json!({"kubeclaw/verdict": verdict, "kubeclaw/notice": "guard says hi"})),
        );
        let deps = guarded(&d, answer).await;
        let bytes = text_of(1024 * 1024);
        let row = ended_job(&d, Some(&bytes), ok_json("TOP-SECRET scan output")).await;
        let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps)).await.unwrap();
        assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)], "{verdict}");
        let text = model_text(&d, &row);
        assert!(!text.contains("output attached") && !text.contains("TOP-SECRET"), "{verdict}: {text}");
        assert!(d.sink.last_end().rich.attachments.is_empty(), "{verdict}: no ref");
        assert_eq!(bound_count(&d).await, 0, "{verdict}: no binding (D15)");
        assert_eq!(columns(&d, &row).await, (None, None, 0), "{verdict}: the flip cleared the columns");
        assert_eq!(task::get_task(&d.pool, row.id).await.unwrap().unwrap().delivery, DeliveryStatus::Delivered, "{verdict}");
        let blobs: i64 = sqlx::query_scalar("SELECT count(*) FROM blob").fetch_one(&d.pool).await.unwrap();
        assert_eq!(blobs, 1, "{verdict}: the blob stays for the orphan sweep");
        let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_notice").fetch_one(&d.pool).await.unwrap();
        assert_eq!(notices, 1, "{verdict}: the guard's notice is unaffected by the suppression (gap 3)");
    }
}

#[tokio::test]
async fn a_missing_blob_delivers_without_output_and_clears_the_columns() {
    let d = world(1).await;
    let row = ended_job(&d, Some(&text_of(4096)), ok_json("the result")).await;
    sqlx::query("DELETE FROM blob").execute(&d.pool).await.unwrap();
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &row);
    assert!(!text.contains("output attached") && text.ends_with("the result"), "{text}");
    assert!(d.sink.last_end().rich.attachments.is_empty());
    assert_eq!(columns(&d, &row).await, (None, None, 0));
    assert_eq!(task::get_task(&d.pool, row.id).await.unwrap().unwrap().delivery, DeliveryStatus::Delivered, "delivery is not wedged");
}

#[tokio::test]
async fn a_task_without_output_is_delivered_exactly_as_before() {
    let d = world(1).await;
    let row = ended_job(&d, None, ok_json("plain result")).await;
    tick(&d).await;
    let text = model_text(&d, &row);
    assert!(!text.contains("output attached") && text.ends_with("plain result"), "{text}");
    assert!(d.sink.last_end().rich.attachments.is_empty());
    assert_eq!(bound_count(&d).await, 0);
}

// ------------------------------------------------------------------ reply guard review of the output file

const GA: &str = "http://ga.test/mcp";

/// `world` plus a reply guard `ga` configured with `hook_cfg` (granted to alice on `chan-1`) that answers with `answer_meta` (None = pass); the capability fake is returned so the test can
/// read the arguments the guard received.
async fn world_guarded(n: usize, hook_cfg: Value, answer_meta: Option<Value>) -> (D, Arc<FakeCapability>) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    seed_capability(&pool, "ga", GA, &["kubeclaw.on_turn_reply"]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind("ga")
        .bind(hook_cfg)
        .execute(&pool)
        .await
        .unwrap();
    grant_both(&pool, &t.principal, "chan-1", "capability:ga").await;
    let cap = Arc::new(
        FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(GA, "kubeclaw.on_turn_reply", CallResult { content: json!([]), is_error: false, structured_content: None }, answer_meta),
    );
    let llm = Arc::new(FakeLlm::scripted(replies(n)));
    let sink = Arc::new(RecordingSink::default());
    let deps = deps_for(&pool, llm.clone(), sink.clone(), cap.clone());
    (D { pool, _g: g, principal: t.principal, deps, llm, sink, conv: t.conv }, cap)
}

/// The `reason` of every audit row the reply guard `ga` wrote, in order.
async fn guard_audit_reasons(d: &D) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'guard:ga' ORDER BY id").fetch_all(&d.pool).await.unwrap()
}

fn guard_args(cap: &FakeCapability) -> Vec<Value> {
    cap.arguments().into_iter().filter(|(e, _)| e == GA).map(|(_, a)| a).collect()
}

#[tokio::test]
async fn an_include_rich_guard_on_a_task_result_turn_receives_the_output_bytes() {
    use base64::Engine;
    let (d, cap) = world_guarded(1, json!({"kubeclaw.on_turn_reply": {"include_rich": true}}), None).await;
    let bytes = text_of(1024);
    let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let args = guard_args(&cap);
    assert_eq!(args.len(), 1, "the task follow-up is a covered turn: {args:?}");
    assert_eq!(args[0]["turn_kind"], "task_result");
    assert_eq!(
        args[0]["rich"],
        json!({"attachments": [{"source": "task", "name": "output.txt", "mimeType": "text/plain", "size": 1024, "sha256": sha(&bytes),
                                 "data": base64::engine::general_purpose::STANDARD.encode(&bytes)}],
               "links": []}),
        "the whole file reaches the guard, not the 16 000-character preview"
    );
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnReplyArgs, &args[0]).unwrap();
    // a pass delivers the ref by reference, as before
    assert_eq!(d.sink.last_end().rich.attachments.len(), 1);
    assert_eq!(bound_count(&d).await, 1);
}

#[tokio::test]
async fn an_over_budget_task_output_is_omitted_and_the_guard_still_passes() {
    let (d, cap) = world_guarded(1, json!({"kubeclaw.on_turn_reply": {"include_rich": true}}), None).await;
    let bytes = text_of(5 * 1024 * 1024);
    let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let args = guard_args(&cap);
    assert_eq!(args.len(), 1);
    let item = &args[0]["rich"]["attachments"][0];
    assert_eq!((item["source"].as_str(), item["size"].as_u64(), item["data_omitted"].as_bool()), (Some("task"), Some(5 * 1024 * 1024), Some(true)), "{item}");
    assert!(item.get("data").is_none());
    assert_eq!(item["sha256"], sha(&bytes), "metadata still identifies the file");
    assert_eq!(d.sink.last_end().rich.attachments.len(), 1, "an omitted item is not a failure: the pass delivers the ref");
}


/// A bound output whose ref cannot be matched to its stored blob (the recorded size is off by one, so the fetched length differs) makes the
/// view unavailable: a closed opted-in guard is a Failure (the reply is withheld and the guard was never called with a partial view), a
/// fail-open one is skipped and the original reply and its attachment stand. (A MISSING blob is unreachable through a real task turn: the
/// preview read that precedes the turn already drops a ref whose blob is absent; it is covered by `a_missing_bound_blob_is_an_error` and by
/// the injected `ReplyRich::Unavailable` test.)
#[tokio::test]
async fn a_bound_output_that_cannot_be_read_fails_a_closed_reply_guard_and_an_open_one_passes() {
    for (cfg, closed) in [
        (json!({"kubeclaw.on_turn_reply": {"include_rich": true}}), true),
        (json!({"kubeclaw.on_turn_reply": {"include_rich": true, "on_error": "open"}}), false),
    ] {
        let (d, cap) = world_guarded(1, cfg, None).await;
        let bytes = text_of(1024);
        let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
        sqlx::query("UPDATE task SET output_size = output_size + 1 WHERE id = $1").bind(row.id.0).execute(&d.pool).await.unwrap();
        assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
        assert!(guard_args(&cap).is_empty(), "closed={closed}: the guard is never called with a partial view");
        let end = d.sink.last_end();
        let audit = guard_audit_reasons(&d).await;
        if closed {
            assert_eq!(end.text, "reply withheld: guard ga unavailable");
            assert!(end.rich.attachments.is_empty(), "a withheld reply carries no rich output");
            assert_eq!(audit, vec!["reply_guard_failed".to_string()]);
        } else {
            assert_eq!(end.text, "reply 0", "the original reply stands");
            assert_eq!(end.rich.attachments.len(), 1, "and so does the attachment");
            assert!(audit.is_empty(), "an open failure writes no row");
        }
    }
}

/// A drop on a task-result turn: the model's text is delivered, the End carries no attachment, and the output file STAYS bound to the
/// conversation (it was stored before the turn; it is only left off the End).
#[tokio::test]
async fn drop_rich_on_a_task_result_turn_leaves_the_output_bound_but_off_the_end() {
    let (d, cap) = world_guarded(1, json!({"kubeclaw.on_turn_reply": {"include_rich": true}}), Some(json!({"kubeclaw/drop_rich": true}))).await;
    let bytes = text_of(1024);
    let row = ended_job(&d, Some(&bytes), ok_json("scan finished")).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(guard_args(&cap).len(), 1);
    let end = d.sink.last_end();
    assert_eq!(end.text, "reply 0", "the model's text, unchanged");
    assert!(end.rich.attachments.is_empty());
    assert_eq!(bound_count(&d).await, 1, "the output file stays bound to the conversation");
    let audit = guard_audit_reasons(&d).await;
    assert_eq!(audit, vec!["reply_rich_dropped".to_string()]);
}

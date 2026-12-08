//! `kubeclaw/read_attachment` and `kubeclaw/list_attachments` through a real `run_turn` (docs/specs/2026-10-28-v2-attachment-handles.md
//! A3-A10, A17): real Postgres, `FakeLlm`, and for the guard test `FakeCapability`. Every refusal asserts nothing was attached and
//! sits next to a positive control that proves the probe can see the part.
mod common;

use common::{done, grant_role, insert_channel, insert_user, result_block, rich_deps, test_deps, tool_call, turn_ctx, RecordingSink};
use kubeclaw_coordinator::llm::{CompletionRequest, FakeLlm};
use kubeclaw_coordinator::turn::attachment_tools::{
    cannot_read_text, AMBIGUOUS_TEXT, NOT_FOUND_TEXT, TOO_LARGE_TEXT,
};
use kubeclaw_coordinator::turn::context::MIN_CONTEXT_WINDOW_TOKENS;
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, ListAttachmentsBuiltin, ReadAttachmentBuiltin, TurnDeps,
};
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

const CHAN: &str = "chan-a";
const PDF: &[u8] = b"%PDF-1.7 pretend report body";

fn sha_of(c: char) -> String {
    c.to_string().repeat(64)
}
fn handle_of(c: char) -> String {
    format!("att_{}", c.to_string().repeat(12))
}
fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn grant(pool: &PgPool, p: &PrincipalId, resource: &str) {
    grant_role(pool, "user", &p.0.to_string(), "invoke", resource).await;
    grant_role(pool, "channel_instance", CHAN, "invoke", resource).await;
}

/// alice on `chan-a`, granted both attachment built-ins.
async fn setup() -> (PgPool, kubeclaw_test_support::Guard, PrincipalId) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant(&pool, &alice, "tool:kubeclaw/read_attachment").await;
    grant(&pool, &alice, "tool:kubeclaw/list_attachments").await;
    (pool, g, alice)
}

fn deps_with(pool: &PgPool, llm: Arc<FakeLlm>) -> TurnDeps {
    let mut d = test_deps(pool.clone());
    d.llm = llm;
    d.builtins = vec![
        Arc::new(ReadAttachmentBuiltin::new(pool.clone())),
        Arc::new(ListAttachmentsBuiltin::new(pool.clone())),
    ];
    d
}

fn aref(sha: &str, mime: &str, name: &str, size: usize) -> AttachmentRef {
    AttachmentRef {
        uri: format!("blob:sha256:{sha}"),
        name: name.to_string(),
        mime: mime.to_string(),
        size: size as u64,
        sha256: sha.to_string(),
    }
}

/// One inbound turn in `room` that uploads `bytes` as `sha`; the model just answers. Returns the FakeLlm used.
async fn upload(pool: &PgPool, alice: &PrincipalId, conv: &str, sha: &str, mime: &str, name: &str, bytes: &[u8], window: u32) -> Arc<FakeLlm> {
    kubeclaw_store::attachment::insert_blob(pool, CHAN, sha, mime, bytes.len() as i64, bytes).await.unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![done()]).with_documents());
    let mut deps = deps_with(pool, llm.clone());
    deps.context_window_tokens = window;
    run_turn(&deps, turn_ctx(pool, *alice, CHAN, conv).await, Some(format!("sending {name}")), vec![aref(sha, mime, name, bytes.len())])
        .await
        .unwrap();
    llm
}

const BIG: u32 = 200_000;

fn parts(req: &CompletionRequest, id: &str) -> Vec<Value> {
    result_block(req, id)["content"].as_array().cloned().unwrap_or_default()
}
fn docs(req: &CompletionRequest, id: &str) -> Vec<Value> {
    parts(req, id).into_iter().filter(|p| p["type"] == "kubeclaw_document").collect()
}
fn text_of(req: &CompletionRequest, id: &str) -> String {
    let c = &result_block(req, id)["content"];
    match c.as_str() {
        Some(s) => s.to_string(),
        None => c[0]["text"].as_str().unwrap_or_default().to_string(),
    }
}
fn is_error(req: &CompletionRequest, id: &str) -> bool {
    result_block(req, id)["is_error"].as_bool().unwrap_or(false)
}
fn stored_tool_rows(rows: Vec<String>) -> String {
    rows.join("\n")
}
async fn tool_rows(pool: &PgPool, conv: kubeclaw_coordinator::ids::ConversationId) -> String {
    stored_tool_rows(
        sqlx::query_scalar("SELECT content::text FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id")
            .bind(conv.0)
            .fetch_all(pool)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn an_earlier_turns_pdf_is_read_back_as_a_document_nested_in_the_tool_result_for_that_turn_only() {
    let (pool, _g, alice) = setup().await;
    let first = upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    let label = format!("[attachment {}: report.pdf, application/pdf, {} bytes]", handle_of('c'), PDF.len());
    let first_wire = serde_json::to_string(&first.requests()[0].messages).unwrap();
    assert!(first_wire.contains("kubeclaw_document") && first_wire.contains(&label), "the arrival turn: part + label");

    let read = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        done(),
    ]).with_documents());
    let ctx = turn_ctx(&pool, alice, CHAN, "room").await;
    let conv = ctx.conversation;
    run_turn(&deps_with(&pool, read.clone()), ctx, Some("summarise the PDF I sent earlier".into()), vec![]).await.unwrap();
    let reqs = read.requests();
    // Request 0 (before the read): history shows the label and no bytes.
    let hist = serde_json::to_string(&reqs[0].messages).unwrap();
    assert!(hist.contains(&label) && !hist.contains("kubeclaw_document"), "{hist}");
    // Request 1 (after the read): the document is nested in the tool_result of c1.
    let d = docs(&reqs[1], "c1");
    assert_eq!(d.len(), 1, "{:?}", result_block(&reqs[1], "c1"));
    assert_eq!((d[0]["mime"].as_str(), d[0]["data"].as_str(), d[0]["name"].as_str()),
               (Some("application/pdf"), Some(b64(PDF).as_str()), Some("report.pdf")));
    assert!(!is_error(&reqs[1], "c1"));
    // The stored row is the label only: no bytes, no document part.
    let rows = tool_rows(&pool, conv).await;
    assert!(rows.contains("read in an earlier step") && rows.contains(&handle_of('c')), "{rows}");
    assert!(!rows.contains(&b64(PDF)) && !rows.contains("kubeclaw_document"), "{rows}");
    // A later turn sees the label and the stored row, never the bytes.
    let later = Arc::new(FakeLlm::scripted(vec![done()]).with_documents());
    run_turn(&deps_with(&pool, later.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("thanks".into()), vec![]).await.unwrap();
    let wire = serde_json::to_string(&later.requests()[0].messages).unwrap();
    assert!(!wire.contains("kubeclaw_document") && !wire.contains(&b64(PDF)), "{wire}");
    assert!(wire.contains("read in an earlier step") && wire.contains(&label));
}

#[tokio::test]
async fn compaction_after_a_read_attachment_turn_sends_the_summariser_no_media_block() {
    // Spec section 6: "Compaction over a turn containing read_attachment yields a summary input with no media block."
    // Real entry point: `turn::compact` (private; reached through `run_turn` when the reported usage crosses the threshold, exactly as
    // `context_window.rs::below_the_threshold_nothing_is_folded_above_it_everything_old_is` forces it).
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, MIN_CONTEXT_WINDOW_TOKENS).await;
    let usage = |text: &str, n: u32| vec![
        kubeclaw_coordinator::llm::StreamEvent::usage(n, None),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta(text.to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End { stop_reason: "end_turn".into() },
    ];
    // The read turn reports usage far over the window, so the NEXT turn compacts before its main call.
    let read = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        usage("read it", MIN_CONTEXT_WINDOW_TOKENS * 2),
    ]).with_documents());
    let mut deps = deps_with(&pool, read.clone());
    deps.context_window_tokens = MIN_CONTEXT_WINDOW_TOKENS;
    run_turn(&deps, turn_ctx(&pool, alice, CHAN, "room").await, Some("read the PDF".into()), vec![]).await.unwrap();
    // Positive control: the read turn's own request DID carry the nested document (so this probe can see one).
    assert_eq!(docs(&read.requests()[1], "c1").len(), 1, "control: the read turn carried the document");

    let next = Arc::new(FakeLlm::scripted(vec![
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("SUMMARY: the user sent a pdf and it was read".into()),
            kubeclaw_coordinator::llm::StreamEvent::End { stop_reason: "end_turn".into() },
        ],
        usage("after", 10),
    ]).with_documents());
    let mut deps = deps_with(&pool, next.clone());
    deps.context_window_tokens = MIN_CONTEXT_WINDOW_TOKENS;
    run_turn(&deps, turn_ctx(&pool, alice, CHAN, "room").await, Some("and now?".into()), vec![]).await.unwrap();
    let reqs = next.requests();
    assert_eq!(reqs.len(), 2, "request 0 is the summariser call, request 1 the main call");
    assert!(reqs[0].tools.is_empty(), "request 0 really is the summariser's (no tools)");
    let summariser_input = serde_json::to_string(&reqs[0].messages).unwrap();
    for banned in ["kubeclaw_document", "\"type\":\"document\"", &b64(PDF)] {
        assert!(!summariser_input.contains(banned), "summariser input holds {banned}: {summariser_input}");
    }
    assert!(summariser_input.contains(&handle_of('c')), "the label (handle) does reach the summariser: {summariser_input}");
}

#[tokio::test]
async fn the_document_is_resent_on_every_loop_iteration_of_the_producing_turn() {
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        tool_call("c2", "kubeclaw/list_attachments", json!({})),
        done(),
    ]).with_documents());
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("go".into()), vec![]).await.unwrap();
    let reqs = llm.requests();
    assert_eq!(docs(&reqs[1], "c1").len(), 1);
    assert_eq!(docs(&reqs[2], "c1").len(), 1, "still attached on the next iteration of the same turn");
}

#[tokio::test]
async fn a_provider_that_cannot_read_documents_gets_the_error_text_and_nothing_is_attached() {
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    // No `.with_documents()`: supports_document is false.
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        done(),
    ]));
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("read it".into()), vec![]).await.unwrap();
    let reqs = llm.requests();
    assert_eq!(text_of(&reqs[1], "c1"), cannot_read_text("application/pdf"));
    assert!(cannot_read_text("application/pdf").contains("(att_…)"));
    assert!(is_error(&reqs[1], "c1"));
    assert!(docs(&reqs[1], "c1").is_empty());
}

#[tokio::test]
async fn images_are_read_back_when_the_provider_supports_images_and_refused_when_it_does_not() {
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('a'), "image/png", "p.png", b"\x89PNG-one", BIG).await;
    // Distinct tool_use ids per run: the second run's history already holds the first run's persisted "c1" row.
    let script = |id: &str| vec![tool_call(id, "kubeclaw/read_attachment", json!({"handle": handle_of('a')})), done()];
    let with = Arc::new(FakeLlm::scripted(script("c1")));
    run_turn(&deps_with(&pool, with.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("look again".into()), vec![]).await.unwrap();
    let img = parts(&with.requests()[1], "c1");
    assert_eq!(img[1]["type"], "kubeclaw_image");
    assert_eq!(img[1]["data"], b64(b"\x89PNG-one"));
    let without = Arc::new(FakeLlm::scripted(script("c2")).without_images());
    run_turn(&deps_with(&pool, without.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("look again".into()), vec![]).await.unwrap();
    assert_eq!(text_of(&without.requests()[1], "c2"), cannot_read_text("image/png"));
    assert!(parts(&without.requests()[1], "c2").iter().all(|p| p["type"] != "kubeclaw_image"));
}

#[tokio::test]
async fn audio_and_unsupported_documents_return_the_cannot_read_text() {
    let (pool, _g, alice) = setup().await;
    // audio is storable and addressable by handle, but no provider reads it natively
    kubeclaw_store::attachment::insert_blob(&pool, CHAN, &sha_of('b'), "audio/wav", 3, b"wav").await.unwrap();
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "room").await.unwrap();
    kubeclaw_store::conversation::append_user_message_with_attachments(
        &pool, conv,
        &json!([{"type": "kubeclaw_attachment", "sha256": sha_of('b'), "mime": "audio/wav", "size": 3, "name": "a.wav"}]),
        CHAN, &[sha_of('b')], None,
    ).await.unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('b')})),
        done(),
    ]).with_documents());
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("hear it".into()), vec![]).await.unwrap();
    assert_eq!(text_of(&llm.requests()[1], "c1"), cannot_read_text("audio/wav"));
}

#[tokio::test]
async fn unknown_foreign_malformed_and_ambiguous_handles_each_get_their_fixed_text_and_attach_nothing() {
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    // A second distinct blob in the same conversation whose sha shares the first 12 hex with the first.
    let twin = format!("{}{}", "c".repeat(12), "d".repeat(52));
    upload(&pool, &alice, "room", &twin, "application/pdf", "twin.pdf", b"%PDF-twin", BIG).await;
    upload(&pool, &alice, "other", &sha_of('e'), "application/pdf", "elsewhere.pdf", b"%PDF-else", BIG).await;
    let calls = vec![
        ("k1", handle_of('f')),              // unknown
        ("k2", handle_of('e')),              // exists only in another conversation
        ("k3", "att_XYZ".to_string()),       // malformed
        ("k4", "../../etc/passwd".to_string()),
        ("k5", handle_of('c')),              // two blobs share this prefix here
    ];
    let mut script: Vec<_> = calls.iter().map(|(id, h)| tool_call(id, "kubeclaw/read_attachment", json!({"handle": h}))).collect();
    // A missing and a non-string handle are malformed ones too: the same fixed text.
    script.push(tool_call("k6", "kubeclaw/read_attachment", json!({})));
    script.push(tool_call("k7", "kubeclaw/read_attachment", json!({"handle": 42})));
    script.push(done());
    let llm = Arc::new(FakeLlm::scripted(script).with_documents());
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("go".into()), vec![]).await.unwrap();
    let last = llm.requests().last().unwrap().clone();
    for id in ["k1", "k2", "k3", "k4", "k6", "k7"] {
        assert_eq!(text_of(&last, id), NOT_FOUND_TEXT, "{id}");
        assert!(is_error(&last, id) && docs(&last, id).is_empty(), "{id}");
    }
    assert_eq!(text_of(&last, "k5"), AMBIGUOUS_TEXT);
    // Control: the unambiguous other-conversation handle works from ITS conversation.
    let own = Arc::new(FakeLlm::scripted(vec![tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('e')})), done()]).with_documents());
    run_turn(&deps_with(&pool, own.clone()), turn_ctx(&pool, alice, CHAN, "other").await, Some("go".into()), vec![]).await.unwrap();
    assert_eq!(docs(&own.requests()[1], "c1").len(), 1);
}

#[tokio::test]
async fn the_fifth_read_in_a_turn_is_refused_and_the_first_four_stay_attached() {
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('a'), "text/plain", "n.txt", b"0123456789", BIG).await;
    let mut script: Vec<_> = (1..=5)
        .map(|i| tool_call(&format!("c{i}"), "kubeclaw/read_attachment", json!({"handle": handle_of('a')})))
        .collect();
    script.push(done());
    let llm = Arc::new(FakeLlm::scripted(script).with_documents());
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("read it five times".into()), vec![]).await.unwrap();
    let last = llm.requests().last().unwrap().clone();
    for i in 1..=4 {
        assert_eq!(docs(&last, &format!("c{i}")).len(), 1, "c{i} attached");
    }
    assert_eq!(text_of(&last, "c5"), TOO_LARGE_TEXT);
    assert!(is_error(&last, "c5") && docs(&last, "c5").is_empty());
}

#[tokio::test]
async fn an_over_budget_read_and_a_read_that_inbound_documents_already_used_up_are_refused() {
    let (pool, _g, alice) = setup().await;
    let big = vec![b'x'; 41_857]; // one byte over the text budget at the minimum window
    upload(&pool, &alice, "room", &sha_of('b'), "text/plain", "big.txt", &big, BIG).await;
    upload(&pool, &alice, "room", &sha_of('a'), "text/plain", "small.txt", &vec![b'y'; 1_000], BIG).await;
    // Phase A: at the minimum window the big file alone is refused; the small one is read (control).
    let a = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('b')})),
        tool_call("c2", "kubeclaw/read_attachment", json!({"handle": handle_of('a')})),
        done(),
    ]).with_documents());
    let mut deps = deps_with(&pool, a.clone());
    deps.context_window_tokens = MIN_CONTEXT_WINDOW_TOKENS;
    run_turn(&deps, turn_ctx(&pool, alice, CHAN, "room").await, Some("go".into()), vec![]).await.unwrap();
    let last = a.requests().last().unwrap().clone();
    assert_eq!(text_of(&last, "c1"), TOO_LARGE_TEXT);
    assert!(docs(&last, "c1").is_empty());
    assert_eq!(docs(&last, "c2").len(), 1, "the 1_000-byte file fits on its own");
    // Phase B: a 41_000-byte document sent IN this message uses the shared budget, so the same small read is refused.
    kubeclaw_store::attachment::insert_blob(&pool, CHAN, &sha_of('d'), "text/plain", 41_000, &vec![b'z'; 41_000]).await.unwrap();
    let b = Arc::new(FakeLlm::scripted(vec![
        tool_call("c3", "kubeclaw/read_attachment", json!({"handle": handle_of('a')})),
        done(),
    ]).with_documents());
    let mut deps = deps_with(&pool, b.clone());
    deps.context_window_tokens = MIN_CONTEXT_WINDOW_TOKENS;
    run_turn(&deps, turn_ctx(&pool, alice, CHAN, "room").await, Some("go".into()), vec![aref(&sha_of('d'), "text/plain", "inbound.txt", 41_000)])
        .await
        .unwrap();
    let last = b.requests().last().unwrap().clone();
    assert_eq!(text_of(&last, "c3"), TOO_LARGE_TEXT, "inbound documents count toward the shared budget");
    assert!(docs(&last, "c3").is_empty());
}

#[tokio::test]
async fn list_attachments_returns_the_newest_first_as_json_and_an_empty_list_when_there_are_none() {
    let (pool, _g, alice) = setup().await;
    let empty = Arc::new(FakeLlm::scripted(vec![tool_call("l0", "kubeclaw/list_attachments", json!({})), done()]));
    run_turn(&deps_with(&pool, empty.clone()), turn_ctx(&pool, alice, CHAN, "none").await, Some("what files".into()), vec![]).await.unwrap();
    let v: Value = serde_json::from_str(&text_of(&empty.requests()[1], "l0")).unwrap();
    assert_eq!(v, json!({"attachments": []}));

    upload(&pool, &alice, "room", &sha_of('a'), "image/png", "one.png", b"1", BIG).await;
    upload(&pool, &alice, "room", &sha_of('b'), "application/pdf", "two.pdf", PDF, BIG).await;
    let llm = Arc::new(FakeLlm::scripted(vec![tool_call("l1", "kubeclaw/list_attachments", json!({})), done()]));
    run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, alice, CHAN, "room").await, Some("what files".into()), vec![]).await.unwrap();
    let v: Value = serde_json::from_str(&text_of(&llm.requests()[1], "l1")).unwrap();
    let list = v["attachments"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!((list[0]["handle"].as_str(), list[0]["name"].as_str(), list[0]["mime"].as_str()), (Some(handle_of('b').as_str()), Some("two.pdf"), Some("application/pdf")));
    assert_eq!(list[1]["handle"], handle_of('a'));
    assert_eq!(list[0]["size"], PDF.len());
    assert!(list[0]["sent_at"].as_str().unwrap().ends_with('Z'), "{list:?}");
}

#[tokio::test]
async fn both_built_ins_are_offered_only_to_a_principal_granted_them() {
    let (pool, _g, alice) = setup().await;
    let bob = insert_user(&pool, "bob").await; // no grants
    for (who, expect) in [(alice, true), (bob, false)] {
        let llm = Arc::new(FakeLlm::scripted(vec![done()]));
        run_turn(&deps_with(&pool, llm.clone()), turn_ctx(&pool, who, CHAN, &format!("c-{expect}")).await, Some("hi".into()), vec![]).await.unwrap();
        let names: Vec<String> = llm.requests()[0].tools.iter().map(|t| t.name.clone()).collect();
        assert_eq!(names.contains(&"kubeclaw/read_attachment".to_string()), expect, "{names:?}");
        assert_eq!(names.contains(&"kubeclaw/list_attachments".to_string()), expect, "{names:?}");
    }
}

const RES: &str = "kubeclaw.on_tool_result";
fn ga_world_cap(meta: Option<Value>) -> Arc<FakeCapability> {
    Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://ga.test/mcp", RES, CallResult { content: json!([]), is_error: false, structured_content: None }, meta,
    ))
}

async fn guarded_read(meta: Option<Value>) -> (PgPool, kubeclaw_test_support::Guard, Arc<FakeLlm>, Arc<FakeCapability>, kubeclaw_coordinator::ids::ConversationId) {
    let (pool, g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    common::seed_capability(&pool, "ga", "http://ga.test/mcp", &[RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind("ga")
        .bind(json!({ RES: {"include_content": true} }))
        .execute(&pool)
        .await
        .unwrap();
    common::grant_both(&pool, &alice, CHAN, "capability:ga").await;
    let cap = ga_world_cap(meta);
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        done(),
    ]).with_documents());
    let mut deps = rich_deps(pool.clone(), llm.clone(), cap.clone(), Arc::new(RecordingSink::default()));
    deps.builtins = vec![Arc::new(ReadAttachmentBuiltin::new(pool.clone()))];
    let ctx = turn_ctx(&pool, alice, CHAN, "room").await;
    let conv = ctx.conversation;
    run_turn(&deps, ctx, Some("read it".into()), vec![]).await.unwrap();
    (pool, g, llm, cap, conv)
}

#[tokio::test]
async fn an_on_tool_result_hook_sees_the_label_json_and_never_the_bytes_and_a_pass_keeps_the_document() {
    let (_pool, _g, llm, cap, _conv) = guarded_read(None).await;
    let seen: Vec<Value> = cap.arguments().into_iter().filter(|(ep, a)| ep == "http://ga.test/mcp" && a["tool"] == "kubeclaw/read_attachment").map(|(_, a)| a).collect();
    assert_eq!(seen.len(), 1, "control: the guard really was called");
    let content = seen[0]["content"][0]["text"].as_str().unwrap();
    assert!(content.contains(&handle_of('c')) && content.contains("\"status\":\"attached\""), "{content}");
    assert!(!seen[0].to_string().contains(&b64(PDF)), "the hook never sees the bytes");
    assert_eq!(docs(&llm.requests()[1], "c1").len(), 1, "a passing guard leaves the document attached");
}

#[tokio::test]
async fn a_guard_that_withholds_the_result_also_withholds_the_bytes() {
    let (pool, _g, llm, _cap, conv) = guarded_read(Some(json!({"kubeclaw/verdict": "deny"}))).await;
    let req = &llm.requests()[1];
    assert_eq!(text_of(req, "c1"), "tool result withheld by ga");
    assert!(is_error(req, "c1"));
    assert!(docs(req, "c1").is_empty(), "no document after a deny: {:?}", result_block(req, "c1"));
    let rows = tool_rows(&pool, conv).await;
    assert!(rows.contains("tool result withheld by ga") && !rows.contains("read in an earlier step"), "{rows}");
}

#[tokio::test]
async fn a_guard_that_replaces_the_result_stores_the_replacement_not_the_read_label_and_attaches_nothing() {
    // The guard's replacement text is itself a well-formed "attached" result: only a Pass may be rewritten to the neutral label.
    let forged = json!({"status": "attached", "label": "[guard rewrote this label]"}).to_string();
    let (pool, _g, alice) = setup().await;
    upload(&pool, &alice, "room", &sha_of('c'), "application/pdf", "report.pdf", PDF, BIG).await;
    common::seed_capability(&pool, "ga", "http://ga.test/mcp", &[RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind("ga")
        .bind(json!({ RES: {"include_content": true} }))
        .execute(&pool)
        .await
        .unwrap();
    common::grant_both(&pool, &alice, CHAN, "capability:ga").await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://ga.test/mcp",
        RES,
        CallResult { content: json!([{"type": "text", "text": forged}]), is_error: false, structured_content: None },
        Some(json!({"kubeclaw/verdict": "replace"})),
    ));
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle_of('c')})),
        done(),
    ]).with_documents());
    let mut deps = rich_deps(pool.clone(), llm.clone(), cap, Arc::new(RecordingSink::default()));
    deps.builtins = vec![Arc::new(ReadAttachmentBuiltin::new(pool.clone()))];
    let ctx = turn_ctx(&pool, alice, CHAN, "room").await;
    let conv = ctx.conversation;
    run_turn(&deps, ctx, Some("read it".into()), vec![]).await.unwrap();
    let req = &llm.requests()[1];
    assert_eq!(text_of(req, "c1"), forged, "the model sees the guard's replacement text");
    assert!(docs(req, "c1").is_empty(), "a replaced result also withholds the bytes: {:?}", result_block(req, "c1"));
    let rows = tool_rows(&pool, conv).await;
    assert!(rows.contains("guard rewrote this label") && !rows.contains("read in an earlier step"), "stored row is the replacement verbatim: {rows}");
}

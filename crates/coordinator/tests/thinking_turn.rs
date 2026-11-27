//! Opt-in model thinking through a real `run_turn` (docs/specs/2026-11-27-v2-thinking.md T1-T5, T8): real Postgres, `FakeLlm` scripting
//! `ThinkingDelta` / `ThinkingBlock` events. Registry-free: the tool the model calls is the built-in `kubeclaw/list_schedules`.

mod common;

use common::{
    done, grant_role, insert_channel, insert_user, result_text, test_deps, tool_call, turn_ctx,
};
use kubeclaw_coordinator::llm::{CompletionRequest, FakeLlm, StreamEvent};
use kubeclaw_coordinator::schedule::ListSchedulesBuiltin;
use kubeclaw_coordinator::turn::read_message::ReadMessageBuiltin;
use kubeclaw_coordinator::turn::{run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::RouteOutcome;
use kubeclaw_store::conversation::append_message;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CHAN: &str = "chan-t";
const BUDGET: u32 = 2048;

/// Records chunks and Ends (text only).
#[derive(Default)]
struct Sink {
    chunks: Mutex<Vec<String>>,
    ends: Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, d: &str) -> anyhow::Result<()> {
        self.chunks.lock().unwrap().push(d.to_string());
        Ok(())
    }
    async fn send_end(
        &self,
        _t: &str,
        text: &str,
        _e: Option<String>,
        _r: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push(text.to_string());
        Ok(RouteOutcome::Delivered)
    }
    async fn send_end_coded(&self, _t: &str, _c: &str, m: &str) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push(format!("ERR {m}"));
        Ok(RouteOutcome::Delivered)
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    llm: Arc<FakeLlm>,
    sink: Arc<Sink>,
    deps: TurnDeps,
}

fn block(sig: &str) -> Value {
    json!({"type": "thinking", "thinking": format!("secret-thought-{sig}"), "signature": sig})
}
fn tb(sig: &str) -> StreamEvent {
    StreamEvent::ThinkingBlock(block(sig))
}
fn td(t: &str) -> StreamEvent {
    StreamEvent::ThinkingDelta(t.to_string())
}
fn end(r: &str) -> StreamEvent {
    StreamEvent::End {
        stop_reason: r.to_string(),
    }
}
fn text(t: &str) -> StreamEvent {
    StreamEvent::TextDelta(t.to_string())
}
fn call(id: &str) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: "kubeclaw/list_schedules".into(),
        arguments: json!({}),
    }
}
fn said(t: &str) -> Vec<StreamEvent> {
    vec![text(t), end("end_turn")]
}

async fn world(script: Vec<Vec<StreamEvent>>, budget: Option<u32>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    for r in ["tool:kubeclaw/list_schedules", "tool:kubeclaw/read_message"] {
        grant_role(&pool, "user", &alice.0.to_string(), "invoke", r).await;
        grant_role(&pool, "channel_instance", CHAN, "invoke", r).await;
    }
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(Sink::default());
    let mut deps = test_deps(pool.clone());
    deps.llm = llm.clone();
    deps.outbound = sink.clone();
    deps.thinking_budget = budget;
    deps.builtins = vec![
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        Arc::new(ReadMessageBuiltin::new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            64_000,
        )),
    ];
    W {
        pool,
        _g: g,
        alice,
        llm,
        sink,
        deps,
    }
}

async fn say(w: &W, msg: &str) {
    let ctx: TurnContext = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(&w.deps, ctx, Some(msg.to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

async fn assistant_rows(w: &W) -> Vec<Value> {
    let rows: Vec<(Value,)> =
        sqlx::query_as("SELECT content FROM message WHERE role = 'assistant' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    rows.into_iter().map(|r| r.0).collect()
}

fn thinking_count(req: &CompletionRequest) -> usize {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .filter(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .count()
}

fn assistant_content(req: &CompletionRequest, nth: usize) -> Value {
    req.messages
        .iter()
        .filter(|m| m.role == kubeclaw_coordinator::llm::Role::Assistant)
        .nth(nth)
        .expect("assistant message")
        .content
        .clone()
}

#[tokio::test]
async fn a_thinking_tool_turn_stores_thinking_first_and_replays_it_unchanged() {
    let w = world(
        vec![
            vec![
                td("secret-thought-S1"),
                tb("S1"),
                text("checking "),
                call("c1"),
                end("tool_use"),
            ],
            vec![
                td("UNIQUE-DELTA-2"),
                tb("S2"),
                text("all done"),
                end("end_turn"),
            ],
        ],
        Some(BUDGET),
    )
    .await;
    say(&w, "go").await;

    let rows = assistant_rows(&w).await;
    assert_eq!(
        rows[0],
        json!([block("S1"), {"type": "text", "text": "checking "},
               {"type": "tool_use", "id": "c1", "name": "kubeclaw/list_schedules", "input": {}}])
    );
    assert_eq!(
        rows[1],
        json!([block("S2"), {"type": "text", "text": "all done"}])
    );

    let reqs = w.llm.requests();
    assert_eq!(
        reqs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(),
        vec![Some(BUDGET), Some(BUDGET)]
    );
    assert_eq!(
        assistant_content(&reqs[1], 0),
        rows[0],
        "the next request carries the stored row unchanged"
    );

    // T5: nothing of the thinking reaches the channel
    assert_eq!(
        *w.sink.ends.lock().unwrap(),
        vec!["checking all done".to_string()]
    );
    let chunks = w.sink.chunks.lock().unwrap().join("|");
    assert!(
        !chunks.contains("secret-thought") && !chunks.contains("UNIQUE-DELTA-2"),
        "{chunks}"
    );
}

#[tokio::test]
async fn thinking_off_later_strips_stored_thinking_and_older_loops_never_replay_it() {
    // turn 1 thinks (budget on); turn 2 runs with thinking off; turn 3 is a fresh loop with thinking on again
    let mut w = world(
        vec![vec![tb("S1"), text("one"), end("end_turn")]],
        Some(BUDGET),
    )
    .await;
    say(&w, "first").await;

    w.llm = Arc::new(FakeLlm::scripted(vec![said("two")]));
    w.deps.llm = w.llm.clone();
    w.deps.thinking_budget = None;
    say(&w, "second").await;
    let r = &w.llm.requests()[0];
    assert_eq!(
        (r.thinking_budget, thinking_count(r)),
        (None, 0),
        "thinking disabled: stored thinking is stripped"
    );

    w.llm = Arc::new(FakeLlm::scripted(vec![said("three")]));
    w.deps.llm = w.llm.clone();
    w.deps.thinking_budget = Some(BUDGET);
    say(&w, "third").await;
    let r = &w.llm.requests()[0];
    assert_eq!(
        r.thinking_budget,
        Some(BUDGET),
        "a new user turn starts a fresh loop with thinking again"
    );
    assert_eq!(
        thinking_count(r),
        0,
        "an older loop's thinking is stripped from the request"
    );
    // the stored rows were never rewritten
    assert_eq!(
        assistant_rows(&w).await[0],
        json!([block("S1"), {"type": "text", "text": "one"}])
    );
}

#[tokio::test]
async fn a_call_without_thinking_makes_the_rest_of_the_loop_go_without_it() {
    // the first call produced no thinking block (off earlier in the loop / the model skipped it): the second call falls back, and so does the third
    let w = world(
        vec![
            vec![text("a"), call("c1"), end("tool_use")],
            vec![tb("S2"), call("c2"), end("tool_use")],
            said("fin"),
        ],
        Some(BUDGET),
    )
    .await;
    say(&w, "go").await;
    let reqs = w.llm.requests();
    assert_eq!(
        reqs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(),
        vec![Some(BUDGET), None, None]
    );
    assert!(
        reqs.iter().all(|r| thinking_count(r) == 0),
        "a fallback call carries no thinking blocks"
    );
}

#[tokio::test]
async fn with_the_budget_unset_nothing_changes() {
    let w = world(
        vec![vec![call("c1"), text("x"), end("tool_use")], said("fin")],
        None,
    )
    .await;
    say(&w, "go").await;
    assert!(w
        .llm
        .requests()
        .iter()
        .all(|r| r.thinking_budget.is_none() && thinking_count(r) == 0));
    for row in assistant_rows(&w).await {
        assert!(!row.to_string().contains("thinking"));
    }
}

#[tokio::test]
async fn a_cut_during_thinking_stores_no_thinking_and_a_cut_after_a_block_keeps_it() {
    // cut before the signature: no ThinkingBlock arrives; today's output-limit path stores the marker row
    let w = world(
        vec![vec![td("long thought"), call("c1"), end("max_tokens")]],
        Some(BUDGET),
    )
    .await;
    say(&w, "go").await;
    let rows = assistant_rows(&w).await;
    assert_eq!(rows.len(), 1, "the tool call was dropped, so the turn ends");
    assert_eq!(
        rows[0],
        json!([{"type": "text", "text": "\n\n[reply cut off: output limit reached]"}])
    );
    drop(w);

    let w = world(
        vec![vec![tb("S1"), text("part"), end("max_tokens")]],
        Some(BUDGET),
    )
    .await;
    say(&w, "go").await;
    assert_eq!(
        assistant_rows(&w).await[0],
        json!([block("S1"), {"type": "text", "text": "part\n\n[reply cut off: output limit reached]"}])
    );
    assert!(!w.sink.ends.lock().unwrap()[0].contains("secret-thought"));
}

#[tokio::test]
async fn read_message_returns_no_thinking() {
    let w = world(vec![], Some(BUDGET)).await;
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "thread-1")
        .await
        .conversation;
    append_message(&w.pool, conv, "user", &json!("q"), None)
        .await
        .unwrap();
    let id = append_message(
        &w.pool,
        conv,
        "assistant",
        &json!([block("SIGNATURE-XYZ"), {"type": "text", "text": "visible-answer"}]),
        None,
    )
    .await
    .unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/read_message", json!({"message_id": id})),
        done(),
    ]));
    let mut w = w;
    w.deps.llm = llm.clone();
    say(&w, "again").await;
    let out = result_text(&llm.requests()[1], "c1");
    assert!(out.contains("visible-answer"), "{out}");
    assert!(
        !out.contains("SIGNATURE-XYZ") && !out.contains("secret-thought"),
        "{out}"
    );
}

#[tokio::test]
async fn compaction_never_sends_thinking_to_the_summariser() {
    use kubeclaw_coordinator::turn::context::SUMMARIZE_SYSTEM_PROMPT;
    let usage = |n: u32| StreamEvent::Usage {
        input_tokens: n,
        output_tokens: None,
    };
    let mut w = world(
        vec![
            vec![
                tb("S1"),
                text(&"padding ".repeat(5_000)),
                usage(1_000),
                call("c1"),
                end("tool_use"),
            ],
            vec![
                tb("S1b"),
                text(&"padding ".repeat(5_000)),
                usage(2_000),
                call("c1b"),
                end("tool_use"),
            ],
            vec![tb("S2"), usage(60_000), call("c2"), end("tool_use")],
            said("SUMMARY-OF-THE-EARLIER-PART"),
            said("final answer"),
        ],
        Some(BUDGET),
    )
    .await;
    w.deps.context_window_tokens = 64_000;
    say(&w, "go").await;
    let reqs = w.llm.requests();
    let summary = reqs
        .iter()
        .find(|r| r.system.as_deref() == Some(SUMMARIZE_SYSTEM_PROMPT))
        .expect("compaction fired");
    assert_eq!(summary.thinking_budget, None);
    let s = format!("{:?}", summary.messages);
    assert!(
        !s.contains("thinking") && !s.contains("secret-thought"),
        "{s}"
    );
    assert!(
        s.contains("kubeclaw/list_schedules") && s.contains("c1"),
        "positive control: the folded tool_use is in the summariser input: {s}"
    );
    // after compaction the main request keeps thinking for exactly the current-loop rows it retains
    let last = reqs.last().unwrap();
    assert_eq!(last.thinking_budget, Some(BUDGET));
    let assistants: Vec<_> = last
        .messages
        .iter()
        .filter(|m| m.role == kubeclaw_coordinator::llm::Role::Assistant)
        .collect();
    assert!(!assistants.is_empty());
    for m in assistants {
        assert!(
            m.content
                .as_array()
                .and_then(|b| b.first())
                .is_some_and(|b| b["type"] == "thinking"),
            "a retained current-loop row keeps its leading thinking block: {m:?}"
        );
    }
    assert!(w
        .sink
        .ends
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .ends_with("final answer"));
}

#[tokio::test]
async fn erasing_the_conversation_removes_the_rows_that_hold_thinking() {
    let w = world(
        vec![vec![tb("S1"), text("hi"), end("end_turn")]],
        Some(BUDGET),
    )
    .await;
    say(&w, "go").await;
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message WHERE content::text LIKE '%secret-thought%'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(held, 1);
    kubeclaw_store::conversation::erase(&w.pool, CHAN, "thread-1")
        .await
        .unwrap()
        .expect("erased");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// A delivery turn never has a user row of its own: it is handed `None` and runs on rows seeded the way a delivery writes them.
async fn deliver(w: &W) {
    let mut ctx: TurnContext = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    ctx.kind = kubeclaw_coordinator::turn::TurnKind::TaskResult;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(&w.deps, ctx, None, Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

fn tool_row(id: &str) -> Value {
    json!([{"type": "tool_result", "tool_use_id": id, "content": "r", "is_error": false}])
}

#[tokio::test]
async fn thinking_on_off_on_across_turns_thinks_normally_when_back_on() {
    let mut w = world(
        vec![
            vec![tb("A1"), call("c1"), end("tool_use")],
            vec![tb("A2"), text("a"), end("end_turn")],
        ],
        Some(BUDGET),
    )
    .await;
    say(&w, "turn a").await;
    let a = w.llm.requests();
    assert_eq!(
        a.iter()
            .map(|r| (r.thinking_budget, thinking_count(r)))
            .collect::<Vec<_>>(),
        vec![(Some(BUDGET), 0), (Some(BUDGET), 1)]
    );

    w.llm = Arc::new(FakeLlm::scripted(vec![said("b")]));
    w.deps.llm = w.llm.clone();
    w.deps.thinking_budget = None;
    say(&w, "turn b").await;
    let b = &w.llm.requests()[0];
    assert_eq!(
        (b.thinking_budget, thinking_count(b)),
        (None, 0),
        "off: stored thinking is stripped"
    );

    w.llm = Arc::new(FakeLlm::scripted(vec![
        vec![tb("C1"), call("c2"), end("tool_use")],
        vec![tb("C2"), text("c"), end("end_turn")],
    ]));
    w.deps.llm = w.llm.clone();
    w.deps.thinking_budget = Some(BUDGET);
    say(&w, "turn c").await;
    let c = w.llm.requests();
    assert_eq!(
        c.iter().map(|r| (r.thinking_budget, thinking_count(r))).collect::<Vec<_>>(),
        vec![(Some(BUDGET), 0), (Some(BUDGET), 1)],
        "back on: the first call thinks and carries none of turn a's, the second carries its own loop's block"
    );
    let last = c[1]
        .messages
        .iter()
        .rev()
        .find(|m| m.role == kubeclaw_coordinator::llm::Role::Assistant)
        .unwrap();
    assert_eq!(last.content[0], block("C1"));
}

#[tokio::test]
async fn a_loop_whose_earlier_call_had_no_thinking_sends_the_next_call_without_it() {
    // the rows of an earlier call made with thinking off (user row, tool_use row without a thinking block, its result); the loop
    // then continues with thinking enabled: that call goes out with no budget and nothing stripped-in
    let w = world(vec![said("continued")], Some(BUDGET)).await;
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "thread-1")
        .await
        .conversation;
    append_message(&w.pool, conv, "user", &json!("q"), None)
        .await
        .unwrap();
    append_message(
        &w.pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "c0", "name": "kubeclaw/list_schedules", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    append_message(&w.pool, conv, "tool", &tool_row("c0"), None)
        .await
        .unwrap();
    deliver(&w).await;
    let r = &w.llm.requests()[0];
    assert_eq!((r.thinking_budget, thinking_count(r)), (None, 0));
}

#[tokio::test]
async fn a_delivery_turn_never_thinks_even_after_a_thinking_reply() {
    let w = world(vec![said("noted")], Some(BUDGET)).await;
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "thread-1")
        .await
        .conversation;
    append_message(&w.pool, conv, "user", &json!("q"), None)
        .await
        .unwrap();
    append_message(
        &w.pool,
        conv,
        "assistant",
        &json!([block("S0"), {"type": "text", "text": "a"}]),
        None,
    )
    .await
    .unwrap();
    // what a task-result delivery writes: a synthetic tool_use row and its result, no user row
    append_message(
        &w.pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "t1", "name": kubeclaw_coordinator::task::TASK_RESULT_TOOL, "input": {"task_id": "x"}}]),
        None,
    )
    .await
    .unwrap();
    append_message(&w.pool, conv, "tool", &tool_row("t1"), None)
        .await
        .unwrap();
    deliver(&w).await;
    let r = &w.llm.requests()[0];
    assert_eq!((r.thinking_budget, thinking_count(r)), (None, 0));
    assert_eq!(*w.sink.ends.lock().unwrap(), vec!["noted".to_string()]);
}

/// Subagent thinking S4: a thinking block carrying U+0000 cannot survive the message table's NUL scrub unchanged, so the REAL parser
/// drops it: the row stores no thinking, and the next call in the loop falls back to no thinking (a stripped replay is accepted).
#[tokio::test]
async fn a_thinking_block_with_a_nul_is_not_stored_and_the_next_call_falls_back() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    fn sse(events: &[(&str, Value)]) -> ResponseTemplate {
        let body: String = events.iter().map(|(n, v)| format!("event: {n}\ndata: {v}\n\n")).collect();
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }
    let server = MockServer::start().await;
    let first = sse(&[
        ("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}})),
        ("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SI\u{0}G"}})),
        ("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
        ("content_block_start", json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "kubeclaw/list_schedules"}})),
        ("content_block_stop", json!({"type": "content_block_stop", "index": 1})),
        ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}})),
    ]);
    let second = sse(&[
        ("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})),
        ("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "fin"}})),
        ("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
        ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}})),
    ]);
    Mock::given(method("POST")).and(path("/anthropic/v1/messages")).respond_with(first).up_to_n_times(1).mount(&server).await;
    Mock::given(method("POST")).and(path("/anthropic/v1/messages")).respond_with(second).mount(&server).await;

    let mut w = world(vec![], Some(BUDGET)).await;
    w.deps.llm = Arc::new(kubeclaw_coordinator::llm::AnthropicProvider::new(server.uri()).with_keyring(kubeclaw_broker::KeyRing::generate("k1")));
    say(&w, "go").await;

    let rows = assistant_rows(&w).await;
    assert_eq!(rows[0], json!([{"type": "tool_use", "id": "toolu_1", "name": "kubeclaw/list_schedules", "input": {}}]), "no thinking stored");
    let bodies: Vec<Value> = server.received_requests().await.unwrap().iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("thinking").is_some(), "the first call asked for thinking");
    assert!(bodies[1].get("thinking").is_none(), "the next call falls back: {}", bodies[1]);
    assert!(!bodies[1].to_string().contains("signature"));
}

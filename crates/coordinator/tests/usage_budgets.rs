//! Usage accounting and budgets, coordinator side (docs/specs/2026-12-01-v2-usage-budgets.md sections 5-7, 10, 12): every model-call
//! site records its usage in the ledger, every enforced site refuses an exhausted budget before the call, compaction is recorded and
//! never refused, and a broken read or write never fails a call. Real Postgres, `FakeLlm` and a wiremock stand-in for the broker.
mod common;

use async_trait::async_trait;
use common::{done, grant_both, insert_channel, insert_user, tool_call, turn_ctx, RecordingSink};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{
    router, ChatConfig, EmbeddingsConfig, GatewayConfig, GatewayState,
};
use kubeclaw_coordinator::llm::{
    CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent,
};
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::{run_turn, TurnDeps};
use kubeclaw_coordinator::usage::{self, ModelPrices, UsageSettings};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::usage::{BudgetSubject, Metric, Period, Source};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::{PgPool, Row as _};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

/// The unmeasured and refusal counters are process-global: every test that can bump them (a turn, a subagent run, a compaction, a
/// gateway call or a record guard) holds this lock for its whole run (`world`, `gateway` and the guard test take it), so a test
/// that reads a counter sees exactly its own bumps.
static COUNTERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CHAN: &str = "chan-a";
const MODEL: &str = "test-model";
/// input 1, output 2, cache write 0.5, cache read 0.1 micro-USD per token.
const PRICES: &str = "test-model=1,2,0.5,0.1;test-chat=3,4,0,0;test-embed=0.5,0,0,0";

fn settings(prices: &str) -> Arc<UsageSettings> {
    Arc::new(UsageSettings {
        prices: ModelPrices::parse(prices).unwrap(),
        deployment_models: vec![],
    })
}

/// One scripted usage event with the provider's split.
fn split(uncached: u32, cache_creation: u32, cache_read: u32, output: Option<u32>) -> StreamEvent {
    StreamEvent::Usage {
        input_tokens: uncached + cache_creation + cache_read,
        uncached_input_tokens: uncached,
        cache_creation_tokens: cache_creation,
        cache_read_tokens: cache_read,
        output_tokens: output,
    }
}

/// `n` uncached input tokens and no output, ending a text answer.
fn answer(n: u32) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta("ok".into()),
        StreamEvent::usage(n, None),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

/// A tool call (`kubeclaw/list_attachments`, which needs nothing) whose call spent `n` uncached input tokens.
fn tool_turn(id: &str, n: u32) -> Vec<StreamEvent> {
    let mut ev = tool_call(id, "kubeclaw/list_attachments", json!({}));
    ev.insert(0, StreamEvent::usage(n, None));
    ev
}

#[derive(Debug)]
struct Ledger {
    principal: Uuid,
    channel: Option<String>,
    conversation: Option<Uuid>,
    turn: Option<Uuid>,
    run: Option<Uuid>,
    source: String,
    via: Option<String>,
    model: String,
    input: i64,
    cache_creation: i64,
    cache_read: i64,
    output: i64,
    cost: Option<i64>,
}

async fn ledger(pool: &PgPool) -> Vec<Ledger> {
    sqlx::query(
        "SELECT principal, channel_instance_id, conversation_id, turn_id, agent_run_id, source, via, model, input_tokens, \
         cache_creation_tokens, cache_read_tokens, output_tokens, cost_microusd FROM llm_usage ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| Ledger {
        principal: r.get("principal"),
        channel: r.get("channel_instance_id"),
        conversation: r.get("conversation_id"),
        turn: r.get("turn_id"),
        run: r.get("agent_run_id"),
        source: r.get("source"),
        via: r.get("via"),
        model: r.get("model"),
        input: r.get("input_tokens"),
        cache_creation: r.get("cache_creation_tokens"),
        cache_read: r.get("cache_read_tokens"),
        output: r.get("output_tokens"),
        cost: r.get("cost_microusd"),
    })
    .collect()
}

/// The rollup rows as `(source, model, calls, unpriced_calls, cost_microusd)`.
async fn rollup(pool: &PgPool) -> Vec<(String, String, i64, i64, i64)> {
    sqlx::query("SELECT source, model, calls, unpriced_calls, cost_microusd FROM llm_usage_daily ORDER BY source, model")
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get("source"), r.get("model"), r.get("calls"), r.get("unpriced_calls"), r.get("cost_microusd")))
        .collect()
}

async fn budget(pool: &PgPool, subject: BudgetSubject, metric: Metric, period: Period, limit: i64) {
    kubeclaw_store::usage::put_budget(pool, &subject, metric, period, limit)
        .await
        .unwrap();
}

/// Spends `tokens` of `principal`'s budget without a model call: one recorded call straight into the ledger.
async fn spend(pool: &PgPool, principal: Uuid, channel: Option<&str>, tokens: i64) {
    kubeclaw_store::usage::record(
        pool,
        &kubeclaw_store::usage::Row {
            principal,
            channel_instance_id: channel.map(str::to_string),
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Gateway,
            via: None,
            model: MODEL.into(),
            input_tokens: tokens,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_microusd: Some(tokens),
        },
    )
    .await
    .unwrap();
}

async fn group_with(pool: &PgPool, name: &str, members: &[PrincipalId]) {
    let gid: Uuid = sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    for m in members {
        sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
            .bind(gid)
            .bind(m.0)
            .execute(pool)
            .await
            .unwrap();
    }
}

fn user(name: &str) -> BudgetSubject {
    BudgetSubject::User(name.into())
}

// ------------------------------------------------------------------------------------------------ turns

struct W {
    _counters: tokio::sync::MutexGuard<'static, ()>,
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: TurnDeps,
    sink: Arc<RecordingSink>,
    alice: PrincipalId,
}

async fn world(llm: Arc<dyn LlmProvider>, prices: &str) -> W {
    let counters = COUNTERS.lock().await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &alice, CHAN, "tool:kubeclaw/list_attachments").await;
    grant_both(&pool, &alice, CHAN, "tool:kubeclaw/run_agent").await;
    grant_both(&pool, &alice, CHAN, "agent:general").await;
    let sink = Arc::new(RecordingSink::default());
    let mut deps = common::rich_deps(
        pool.clone(),
        llm,
        Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        sink.clone(),
    );
    deps.builtins = vec![Arc::new(kubeclaw_coordinator::ListAttachmentsBuiltin::new(
        pool.clone(),
    ))];
    deps.usage = settings(prices);
    W {
        _counters: counters,
        pool,
        _g: g,
        deps,
        sink,
        alice,
    }
}

async fn turn(w: &W, conv: &str, text: &str) -> (Uuid, Option<Uuid>) {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    let ids = (ctx.conversation.0, Uuid::parse_str(&ctx.turn_id.0).ok());
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&w.deps, ctx, Some(text.to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
    ids
}

fn refusal_pattern(text: &str, subject: &str, period: &str) {
    let prefix = format!("usage budget reached ({subject}, {period}); resets at ");
    assert!(text.starts_with(&prefix), "{text}");
    let at = &text[prefix.len()..];
    assert!(
        at.ends_with('Z') && at.parse::<chrono::DateTime<chrono::Utc>>().is_ok(),
        "an RFC3339 UTC instant: {at}"
    );
}

#[tokio::test]
async fn a_turn_is_recorded_with_the_cache_split_the_right_context_and_a_priced_cost() {
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta("hi".into()),
        split(100, 20, 10, None),
        split(100, 20, 10, Some(7)),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]));
    let w = world(llm, PRICES).await;
    let (conversation, turn_id) = turn(&w, "room", "hello").await;
    let rows = ledger(&w.pool).await;
    assert_eq!(
        rows.len(),
        1,
        "later Usage events replace earlier ones: one row per call: {rows:?}"
    );
    let r = &rows[0];
    assert_eq!(
        (
            r.principal,
            r.channel.as_deref(),
            r.source.as_str(),
            r.model.as_str()
        ),
        (w.alice.0, Some(CHAN), "turn", MODEL)
    );
    assert_eq!((r.conversation, r.turn), (Some(conversation), turn_id));
    assert_eq!((r.run, r.via.as_deref()), (None, None));
    assert_eq!(
        (r.input, r.cache_creation, r.cache_read, r.output),
        (100, 20, 10, 7),
        "the uncached input is stored apart from both cache classes"
    );
    // 100*1 + 7*2 + 20*0.5 + 10*0.1 = 125 micro-USD
    assert_eq!(r.cost, Some(125));
    assert_eq!(
        rollup(&w.pool).await,
        vec![("turn".into(), MODEL.into(), 1, 0, 125)]
    );
}

#[tokio::test]
async fn an_unpriced_model_is_recorded_with_a_null_cost_and_counted_unpriced() {
    let w = world(
        Arc::new(FakeLlm::scripted(vec![answer(40)])),
        "other-model=1,1,1,1",
    )
    .await;
    turn(&w, "room", "hello").await;
    let rows = ledger(&w.pool).await;
    assert_eq!((rows.len(), rows[0].cost, rows[0].input), (1, None, 40));
    assert_eq!(
        rollup(&w.pool).await,
        vec![("turn".into(), MODEL.into(), 1, 1, 0)]
    );
}

#[tokio::test]
async fn a_call_without_a_usage_block_writes_no_row_and_counts_unmeasured() {
    let w = world(Arc::new(FakeLlm::scripted(vec![done()])), PRICES).await;
    let before = usage::unmeasured_total(Source::Turn);
    turn(&w, "room", "hello").await;
    assert!(ledger(&w.pool).await.is_empty());
    assert_eq!(usage::unmeasured_total(Source::Turn), before + 1);
}

#[tokio::test]
async fn an_exhausted_budget_refuses_the_turn_before_its_first_model_call_with_the_verbatim_text() {
    let llm = Arc::new(FakeLlm::scripted(vec![answer(1)]));
    let w = world(llm.clone(), PRICES).await;
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 10).await;
    spend(&w.pool, w.alice.0, None, 10).await;
    // A quota bucket that never refills: the refused turn must not consume a unit from it (the budget check runs before the quota).
    kubeclaw_store::quota::ensure_principal_bucket(&w.pool, w.alice.0, "llm_turn", 5.0, 0.0)
        .await
        .unwrap();
    let before = usage::refusals_total(kubeclaw_store::usage::SubjectKind::User, Metric::Tokens);
    turn(&w, "room", "hello").await;
    assert!(llm.requests().is_empty(), "no model call was made");
    assert_eq!(
        llm_turn_tokens(&w.pool, w.alice.0).await,
        5.0,
        "a budget-refused turn costs no llm_turn quota unit"
    );
    // Refused like a quota refusal: before the user row is persisted.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a refused first turn leaves no message row");
    let end = w.sink.last_end();
    refusal_pattern(
        &end.error.expect("the turn ended with the refusal text"),
        "user alice",
        "day",
    );
    assert_eq!(
        usage::refusals_total(kubeclaw_store::usage::SubjectKind::User, Metric::Tokens),
        before + 1
    );
    // control: one token less spent and the same turn runs and is recorded
    drop(w); // the COUNTERS lock is held by the world
    let w2 = world(Arc::new(FakeLlm::scripted(vec![answer(1)])), PRICES).await;
    budget(&w2.pool, user("alice"), Metric::Tokens, Period::Day, 10).await;
    spend(&w2.pool, w2.alice.0, None, 9).await;
    kubeclaw_store::quota::ensure_principal_bucket(&w2.pool, w2.alice.0, "llm_turn", 5.0, 0.0)
        .await
        .unwrap();
    turn(&w2, "room", "hello").await;
    assert!(
        w2.sink.last_end().error.is_none(),
        "{:?}",
        w2.sink.last_end()
    );
    assert_eq!(
        llm_turn_tokens(&w2.pool, w2.alice.0).await,
        4.0,
        "an admitted turn consumes one unit"
    );
}

async fn llm_turn_tokens(pool: &PgPool, principal: Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn' AND channel_instance_id IS NULL",
    )
    .bind(principal)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_budget_used_up_by_the_second_model_call_refuses_the_third_and_ends_the_turn() {
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_turn("c1", 10),
        tool_turn("c2", 10),
        done(),
    ]));
    let w = world(llm.clone(), PRICES).await;
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 20).await;
    turn(&w, "room", "hello").await;
    assert_eq!(
        llm.requests().len(),
        2,
        "the third model call was never made"
    );
    refusal_pattern(
        &w.sink.last_end().error.expect("refusal text"),
        "user alice",
        "day",
    );
    let rows = ledger(&w.pool).await;
    assert_eq!(
        rows.iter().map(|r| r.input).sum::<i64>(),
        20,
        "both calls that ran were recorded"
    );
}

#[tokio::test]
async fn a_cost_budget_counts_priced_micro_usd() {
    let llm = Arc::new(FakeLlm::scripted(vec![answer(100), answer(1)]));
    let w = world(llm.clone(), PRICES).await;
    budget(&w.pool, user("alice"), Metric::CostUsd, Period::Month, 100).await;
    turn(&w, "room", "one").await; // 100 input tokens * 1 = 100 micro-USD: exactly the limit
    assert!(w.sink.last_end().error.is_none());
    turn(&w, "room", "two").await;
    refusal_pattern(
        &w.sink.last_end().error.expect("refusal text"),
        "user alice",
        "month",
    );
    assert_eq!(llm.requests().len(), 1);
}

#[tokio::test]
async fn a_group_budget_sums_the_current_members_and_leaves_non_members_alone() {
    let llm = Arc::new(FakeLlm::scripted(vec![answer(1)]));
    let w = world(llm.clone(), PRICES).await;
    let bob = insert_user(&w.pool, "bob").await;
    group_with(&w.pool, "eng", &[w.alice, bob]).await;
    budget(
        &w.pool,
        BudgetSubject::Group("eng".into()),
        Metric::Tokens,
        Period::Month,
        50,
    )
    .await;
    spend(&w.pool, bob.0, None, 50).await; // a colleague's spend uses up the shared budget
    turn(&w, "room", "hello").await;
    refusal_pattern(
        &w.sink.last_end().error.expect("refusal text"),
        "group eng",
        "month",
    );
    assert!(llm.requests().is_empty());
    // control: a member's spend only counts for the groups it belongs to
    drop(w); // the COUNTERS lock is held by the world
    let w2 = world(Arc::new(FakeLlm::scripted(vec![answer(1)])), PRICES).await;
    let carol = insert_user(&w2.pool, "carol").await;
    group_with(&w2.pool, "eng", &[carol]).await;
    budget(
        &w2.pool,
        BudgetSubject::Group("eng".into()),
        Metric::Tokens,
        Period::Month,
        50,
    )
    .await;
    spend(&w2.pool, carol.0, None, 50).await;
    turn(&w2, "room", "hello").await;
    assert!(w2.sink.last_end().error.is_none(), "alice is in no group");
}

#[tokio::test]
async fn a_channel_budget_refuses_a_turn_on_that_channel_only() {
    let w = world(Arc::new(FakeLlm::scripted(vec![answer(1)])), PRICES).await;
    budget(
        &w.pool,
        BudgetSubject::ChannelInstance(CHAN.into()),
        Metric::Tokens,
        Period::Day,
        30,
    )
    .await;
    spend(&w.pool, Uuid::new_v4(), Some(CHAN), 30).await; // anyone's use of the channel counts
    turn(&w, "room", "hello").await;
    refusal_pattern(
        &w.sink.last_end().error.expect("refusal text"),
        &format!("channel {CHAN}"),
        "day",
    );
    // control: a budget on another channel instance does not apply
    drop(w); // the COUNTERS lock is held by the world
    let w2 = world(Arc::new(FakeLlm::scripted(vec![answer(1)])), PRICES).await;
    insert_channel(&w2.pool, "chan-b").await;
    budget(
        &w2.pool,
        BudgetSubject::ChannelInstance("chan-b".into()),
        Metric::Tokens,
        Period::Day,
        30,
    )
    .await;
    spend(&w2.pool, Uuid::new_v4(), Some("chan-b"), 30).await;
    turn(&w2, "room", "hello").await;
    assert!(w2.sink.last_end().error.is_none());
}

#[tokio::test]
async fn a_broken_budget_read_and_a_broken_ledger_write_never_fail_the_turn() {
    let w = world(Arc::new(FakeLlm::scripted(vec![answer(5)])), PRICES).await;
    sqlx::query("DROP TABLE llm_usage_daily")
        .execute(&w.pool)
        .await
        .unwrap();
    let (checks, writes) = (usage::check_failures_total(), usage::write_failures_total());
    turn(&w, "room", "hello").await;
    let end = w.sink.last_end();
    assert!(end.error.is_none() && end.text == "ok", "{end:?}");
    assert!(
        usage::check_failures_total() > checks,
        "the budget read failed open and was counted"
    );
    assert!(
        usage::write_failures_total() > writes,
        "the ledger write failed and was counted"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_usage")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        n, 0,
        "the failed transaction left no half-written ledger row"
    );
}

/// A provider whose call reports its usage and then never ends (a turn cancelled mid-stream).
struct StallsAfterUsage;

#[async_trait]
impl LlmProvider for StallsAfterUsage {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        use futures::StreamExt as _;
        Ok(Box::pin(
            futures::stream::iter(vec![Ok(split(40, 0, 0, Some(2)))])
                .chain(futures::stream::pending()),
        ))
    }
}

/// Polls until the ledger holds `n` rows (the guard's record runs on its own task).
async fn ledger_len_reaches(pool: &PgPool, n: usize) -> Vec<Ledger> {
    for _ in 0..100 {
        let rows = ledger(pool).await;
        if rows.len() >= n {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ledger(pool).await
}

#[tokio::test]
async fn a_turn_cancelled_after_its_first_usage_event_still_records_that_call() {
    let w = world(Arc::new(StallsAfterUsage), PRICES).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "room").await;
    let ran = tokio::time::timeout(
        Duration::from_millis(1500),
        run_turn(&w.deps, ctx, Some("hello".to_string()), Vec::new()),
    )
    .await;
    assert!(
        ran.is_err(),
        "the stalled turn was cancelled by the timeout"
    );
    let rows = ledger_len_reaches(&w.pool, 1).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].source.as_str(), rows[0].input, rows[0].output),
        ("turn", 40, 2)
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ledger(&w.pool).await.len(), 1, "recorded exactly once");
}

fn guard_ctx(principal: Uuid, source: Source) -> usage::UsageContext {
    usage::UsageContext {
        principal,
        channel_instance: None,
        conversation_id: None,
        turn_id: None,
        agent_run_id: None,
        source,
        via: None,
        tree: None,
    }
}

#[tokio::test]
async fn the_record_guard_records_once_whether_it_finishes_or_is_dropped() {
    let _counters = COUNTERS.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let st = settings(PRICES);
    let new = |source| usage::RecordOnDrop::new(&pool, &st, guard_ctx(alice.0, source), MODEL);

    // dropped after a usage event: recorded on a spawned task
    let mut g = new(Source::Turn);
    g.usage.set(5, 0, 0, Some(3));
    drop(g);
    let rows = ledger_len_reaches(&pool, 1).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].input, rows[0].output, rows[0].cost),
        (5, 3, Some(11))
    );

    // finished: recorded inline, and the guard's drop adds nothing
    let mut g = new(Source::Turn);
    g.usage.set(7, 0, 0, Some(1));
    g.finish().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ledger(&pool).await.len(),
        2,
        "finish recorded once, drop did not repeat it"
    );

    // a measured usage set by the caller wins; dropped before finish still records it once
    let mut g = new(Source::Gateway);
    g.set_measured(Some(usage::Measured {
        model: MODEL.into(),
        split: usage::Split {
            uncached_input: 2,
            cache_creation: 0,
            cache_read: 0,
            output: 2,
        },
    }));
    drop(g);
    assert_eq!(ledger_len_reaches(&pool, 3).await.len(), 3);

    // nothing measured: counted unmeasured, no row (Compaction is the source only this test uses with no usage)
    let before = usage::unmeasured_total(Source::Compaction);
    drop(new(Source::Compaction));
    assert_eq!(usage::unmeasured_total(Source::Compaction), before + 1);
    let before = usage::unmeasured_total(Source::Compaction);
    new(Source::Compaction).finish().await;
    assert_eq!(
        usage::unmeasured_total(Source::Compaction),
        before + 1,
        "finish counts it once, drop does not repeat"
    );
    assert_eq!(ledger(&pool).await.len(), 3);

    // measured but no runtime to spawn on: counted unmeasured instead of lost silently
    let mut g = new(Source::Agent);
    g.usage.set(1, 0, 0, None);
    let before = usage::unmeasured_total(Source::Agent);
    std::thread::spawn(move || drop(g)).join().unwrap();
    assert_eq!(usage::unmeasured_total(Source::Agent), before + 1);
}

// ------------------------------------------------------------------------------------------------ compaction

/// A summary reply that reports its usage.
fn summary_with_usage(text: &str, input: u32, output: u32) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::usage(input, Some(output)),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

#[tokio::test]
async fn compaction_is_recorded_and_never_refused_by_a_budget() {
    // Turn one reports a 60_000 token prompt, over the compaction threshold of the 64_000 window on turn two.
    let llm = Arc::new(FakeLlm::scripted(vec![
        answer(60_000),
        summary_with_usage("SUMMARY: earlier", 500, 40),
        answer(10),
    ]));
    let mut w = world(llm.clone(), PRICES).await;
    w.deps.context_window_tokens = 64_000;
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 60_500).await;
    turn(&w, "room", "one").await;
    assert!(
        w.sink.last_end().error.is_none(),
        "the budget had room for turn one"
    );
    // Turn two is admitted (60_000 < 60_500); its compaction call (540 tokens) uses the budget up and is still made and recorded; the
    // turn's own call is then refused.
    turn(&w, "room", "two").await;
    refusal_pattern(
        &w.sink
            .last_end()
            .error
            .expect("the turn's own model call was refused"),
        "user alice",
        "day",
    );
    assert_eq!(
        llm.requests().len(),
        2,
        "turn one's call and the compaction call, nothing else"
    );
    let rows = ledger(&w.pool).await;
    let sources: Vec<&str> = rows.iter().map(|r| r.source.as_str()).collect();
    assert_eq!(sources, ["turn", "compaction"], "{rows:?}");
    let c = &rows[1];
    assert_eq!(
        (c.input, c.output, c.model.as_str(), c.channel.as_deref()),
        (500, 40, MODEL, Some(CHAN))
    );
    // 500*1 + 40*2
    assert_eq!(c.cost, Some(580));
}

// ------------------------------------------------------------------------------------------------ subagents

/// Parent requests go to `parent`; a subagent run's requests (system prompt starting `SYSTEM_PREFIX`) to `run`.
struct Split2 {
    parent: FakeLlm,
    run: Mutex<VecDeque<Vec<StreamEvent>>>,
}

#[async_trait]
impl LlmProvider for Split2 {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req
            .system
            .as_deref()
            .is_some_and(|s| s.starts_with(SYSTEM_PREFIX))
        {
            return self.parent.complete(req).await;
        }
        let events = self
            .run
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no scripted run turn"))?;
        Ok(Box::pin(futures::stream::iter(
            events.into_iter().map(Ok).collect::<Vec<_>>(),
        )))
    }
}

fn run_agent_call() -> Vec<StreamEvent> {
    tool_call(
        "r1",
        "kubeclaw/run_agent",
        json!({"profile": "general", "task": "do the thing"}),
    )
}

#[tokio::test]
async fn a_subagent_run_is_recorded_with_its_run_id_and_a_refused_run_fails_with_the_text() {
    // Recorded: the parent calls the run, which answers; the parent then answers.
    let mut parent_first = run_agent_call();
    parent_first.insert(0, StreamEvent::usage(10, None));
    let llm = Arc::new(Split2 {
        parent: FakeLlm::scripted(vec![parent_first.clone(), answer(12)]),
        run: Mutex::new(VecDeque::from([vec![
            StreamEvent::TextDelta("report".into()),
            split(30, 0, 5, Some(8)),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]])),
    });
    let w = world(llm, PRICES).await;
    turn(&w, "room", "go").await;
    assert!(w.sink.last_end().error.is_none(), "{:?}", w.sink.last_end());
    let rows = ledger(&w.pool).await;
    let agent: Vec<&Ledger> = rows.iter().filter(|r| r.source == "agent").collect();
    assert_eq!(agent.len(), 1, "{rows:?}");
    let run_id: Uuid = sqlx::query_scalar("SELECT id FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        (
            agent[0].run,
            agent[0].principal,
            agent[0].channel.as_deref()
        ),
        (Some(run_id), w.alice.0, Some(CHAN))
    );
    assert_eq!(
        (
            agent[0].input,
            agent[0].cache_read,
            agent[0].output,
            agent[0].cost
        ),
        // 30*1 + 8*2 + 5*0.1 = 46.5, rounded half up
        (30, 5, 8, Some(47))
    );
    assert_eq!(
        rows.iter().filter(|r| r.source == "turn").count(),
        2,
        "the parent's two calls"
    );

    // Refused: the parent's first call (10 tokens) uses the 10-token budget up, so the run's first call is refused and the run
    // fails with the budget text; the parent's own next call is refused too.
    let llm = Arc::new(Split2 {
        parent: FakeLlm::scripted(vec![parent_first, answer(1)]),
        run: Mutex::new(VecDeque::new()),
    });
    drop(w); // the COUNTERS lock is held by the world
    let w = world(llm, PRICES).await;
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 10).await;
    turn(&w, "room", "go").await;
    let (status, preview): (String, String) =
        sqlx::query_as("SELECT status, result_preview FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    refusal_pattern(&preview, "user alice", "day");
    assert!(
        ledger(&w.pool).await.iter().all(|r| r.source == "turn"),
        "the refused run recorded nothing"
    );
}

/// Parent requests are scripted; a subagent run's call reports its usage and then never ends (a run cut off by its deadline).
struct RunStallsAfterUsage {
    parent: FakeLlm,
}

#[async_trait]
impl LlmProvider for RunStallsAfterUsage {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req
            .system
            .as_deref()
            .is_some_and(|s| s.starts_with(SYSTEM_PREFIX))
        {
            return self.parent.complete(req).await;
        }
        use futures::StreamExt as _;
        Ok(Box::pin(
            futures::stream::iter(vec![Ok(split(30, 0, 0, Some(4)))])
                .chain(futures::stream::pending()),
        ))
    }
}

#[tokio::test]
async fn a_subagent_run_cancelled_by_its_deadline_after_a_usage_event_records_exactly_one_agent_row(
) {
    let llm = Arc::new(RunStallsAfterUsage {
        parent: FakeLlm::scripted(vec![run_agent_call(), answer(1)]),
    });
    let w = world(llm, PRICES).await;
    // A 1 s run deadline: the stored profile floor is 10 s (a CHECK), so the test drops it; the run budget clamps to 1..=600 s.
    sqlx::query("ALTER TABLE agent_profile DROP CONSTRAINT agent_profile_timeout_seconds_check")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_profile SET timeout_seconds = 1 WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    turn(&w, "room", "go").await;
    let status: String = sqlx::query_scalar("SELECT status FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(status, "timed_out", "the run was cut off by its deadline");
    let rows = {
        // the guard's record runs on its own task once the run's future is dropped
        let mut rows = ledger(&w.pool).await;
        for _ in 0..100 {
            if rows.iter().any(|r| r.source == "agent") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            rows = ledger(&w.pool).await;
        }
        rows
    };
    let agent: Vec<&Ledger> = rows.iter().filter(|r| r.source == "agent").collect();
    assert_eq!(agent.len(), 1, "{rows:?}");
    assert_eq!((agent[0].input, agent[0].output), (30, 4));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let again = ledger(&w.pool).await;
    assert_eq!(
        again.iter().filter(|r| r.source == "agent").count(),
        1,
        "recorded exactly once: {again:?}"
    );
}

#[tokio::test]
async fn a_subagent_final_report_call_is_budget_checked_and_skipped_when_refused() {
    // The run (one iteration allowed) makes a tool-call turn that spends the budget exactly; the report call that would follow is
    // not made, and the run keeps its own outcome (max_iterations) rather than failing.
    let mut parent_first = run_agent_call();
    parent_first.insert(0, StreamEvent::usage(10, None));
    let llm = Arc::new(Split2 {
        parent: FakeLlm::scripted(vec![parent_first, answer(1)]),
        run: Mutex::new(VecDeque::from([
            tool_turn("t1", 10),
            vec![
                StreamEvent::TextDelta("report".into()),
                split(1, 0, 0, Some(1)),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
        ])),
    });
    let w = world(llm.clone(), PRICES).await;
    sqlx::query("UPDATE agent_profile SET max_iterations = 1 WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 20).await;
    turn(&w, "room", "go").await;
    let status: String = sqlx::query_scalar("SELECT status FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(status, "max_iterations");
    assert_eq!(
        llm.run.lock().unwrap().len(),
        1,
        "the report call was never made"
    );
    let agent = ledger(&w.pool)
        .await
        .into_iter()
        .filter(|r| r.source == "agent")
        .count();
    assert_eq!(agent, 1, "only the run's loop call was recorded");
}

// ------------------------------------------------------------------------------------------------ gateway

const CHAT_MODEL: &str = "test-chat";
const EMB_MODEL: &str = "test-embed";

struct Gw {
    _counters: tokio::sync::MutexGuard<'static, ()>,
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    live: Arc<LiveTurns>,
    upstream: MockServer,
    state: Arc<GatewayState>,
    _g: kubeclaw_test_support::Guard,
}

impl Gw {
    /// Mints `c`; a turn-mode delegation is bound to a call opened on its live turn, as the coordinator's mint sites do.
    fn mint(&self, mut c: DelegationClaims) -> String {
        common::bind_call(&self.live, &mut c);
        self.ring
            .mint_delegation(&c, Duration::from_secs(120))
            .unwrap()
    }
}

fn gw_cfg() -> GatewayConfig {
    GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec![MODEL.into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: 32,
        max_nested_calls_per_task: 256,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: Some(EmbeddingsConfig {
            upstream: "embeddings".into(),
            path: "/v1/embeddings".into(),
            models: vec![EMB_MODEL.into()],
            max_response_bytes: 8 << 20,
        }),
        chat: Some(ChatConfig {
            upstream: "chat".into(),
            path: "/v1/chat/completions".into(),
            models: vec![CHAT_MODEL.into()],
            max_response_bytes: 8 << 20,
        }),
    }
}

async fn gateway(prices: &str) -> Gw {
    gateway_on(prices, None).await
}

/// `gateway` with the upstream base URL overridden (a custom upstream server instead of the wiremock one).
async fn gateway_on(prices: &str, base: Option<String>) -> Gw {
    let counters = COUNTERS.lock().await;
    let upstream = MockServer::start().await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let live = Arc::new(LiveTurns::default());
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        gw_cfg(),
        &base.unwrap_or_else(|| upstream.uri()),
    )
    .unwrap()
    .with_usage(settings(prices));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(state);
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        _counters: counters,
        addr,
        pool,
        ring,
        live,
        upstream,
        state,
        _g: g,
    }
}

async fn gw_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ($1, $2) RETURNING id"#)
        .bind(name)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn gw_grant(pool: &PgPool, subject_kind: &str, subject_id: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("r-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .unwrap();
}

const RESOURCES: [&str; 3] = ["llm:messages", "llm:chat", "llm:embeddings"];

/// Channel `chan` and human `u` (both granted every LLM resource), capability `rag` using all three operations, a live turn `t1`.
/// Returns the user and its turn token (channel `chan`).
async fn turn_world(gw: &Gw) -> (Uuid, String) {
    insert_channel(&gw.pool, "chan").await;
    let u = gw_user(&gw.pool, "u", "human").await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, 'http://rag:8080/mcp', '{}', '{}', $2)")
        .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
        .bind(json!({"llm": true, "chat": true, "embeddings": true}))
        .execute(&gw.pool)
        .await
        .unwrap();
    for r in RESOURCES {
        gw_grant(&gw.pool, "user", &u.to_string(), r).await;
        gw_grant(&gw.pool, "channel_instance", "chan", r).await;
    }
    std::mem::forget(
        gw.live
            .register("t1", PrincipalId(Uuid::nil()), 0, 4)
            .unwrap(),
    );
    let claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: u.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t1".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    (u, gw.mint(claims.clone()))
}

/// The service principal `svc:rag` (no channel) and its token; needs `turn_world` first for the capability row.
async fn service_token(gw: &Gw) -> (Uuid, String) {
    let svc = gw_user(&gw.pool, "svc:rag", "service").await;
    for r in RESOURCES {
        gw_grant(&gw.pool, "user", &svc.to_string(), r).await;
    }
    let claims = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    (svc, gw.mint(claims.clone()))
}

async fn mock(gw: &Gw, path: &str, status: u16, body: &str, content_type: &str) {
    Mock::given(matchers::method("POST"))
        .and(matchers::path(path))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body.to_string(), content_type))
        .mount(&gw.upstream)
        .await;
}

const MSG_PATH: &str = "/anthropic/v1/messages";
const CHAT_PATH: &str = "/chat/v1/chat/completions";
const EMB_PATH: &str = "/embeddings/v1/embeddings";
const MSG_JSON: &str = r#"{"id":"m","type":"message","usage":{"input_tokens":7,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4}}"#;
const MSG_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":6}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const MSG_SSE_NO_USAGE: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const CHAT_JSON: &str = r#"{"id":"c","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":3,"total_tokens":12}}"#;
const CHAT_SSE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":2,\"total_tokens\":15}}\n\n\
data: [DONE]\n\n";
/// The content chunk and the usage-only chunk (no `[DONE]` yet): what a stream that is cut right after its usage looks like.
const CHAT_SSE_HEAD: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":2,\"total_tokens\":15}}\n\n";
const EMB_JSON: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.5],"index":0}],"model":"test-embed","usage":{"prompt_tokens":20,"total_tokens":20}}"#;

fn msg_body(stream: bool) -> Value {
    json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": stream})
}
fn chat_body(stream: bool) -> Value {
    let mut b = json!({"model": CHAT_MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]});
    if stream {
        b["stream"] = json!(true);
    }
    b
}
fn emb_body() -> Value {
    json!({"model": EMB_MODEL, "input": ["alpha"]})
}

async fn post(
    gw: &Gw,
    path: &str,
    token: &str,
    body: &Value,
) -> (u16, String, reqwest::header::HeaderMap) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .header("x-api-key", token)
        .json(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, resp.text().await.unwrap_or_default(), headers)
}

#[tokio::test]
async fn gateway_calls_are_recorded_with_the_caller_the_capability_and_the_requests_model() {
    let gw = gateway(PRICES).await;
    let (user, tok) = turn_world(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    mock(&gw, CHAT_PATH, 200, CHAT_JSON, "application/json").await;
    mock(&gw, EMB_PATH, 200, EMB_JSON, "application/json").await;
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
    assert_eq!(
        post(&gw, "/v1/chat/completions", &tok, &chat_body(false))
            .await
            .0,
        200
    );
    assert_eq!(post(&gw, "/v1/embeddings", &tok, &emb_body()).await.0, 200);
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    for r in &rows {
        assert_eq!(
            (
                r.principal,
                r.channel.as_deref(),
                r.source.as_str(),
                r.via.as_deref()
            ),
            (user, Some("chan"), "gateway", Some("capability:rag")),
            "{r:?}"
        );
        assert_eq!(r.turn, None, "t1 is not a UUID");
    }
    let by = |m: &str| {
        rows.iter()
            .find(|r| r.model == m)
            .unwrap_or_else(|| panic!("no row for {m}: {rows:?}"))
    };
    let m = by(MODEL);
    assert_eq!(
        (m.input, m.cache_creation, m.cache_read, m.output),
        (7, 2, 3, 4)
    );
    assert_eq!(m.cost, Some(7 + 8 + 1)); // 7*1 + 4*2 + 2*0.5 + 3*0.1 = 16.3 -> 16
    let c = by(CHAT_MODEL);
    assert_eq!((c.input, c.output, c.cost), (9, 3, Some(9 * 3 + 3 * 4)));
    let e = by(EMB_MODEL);
    assert_eq!((e.input, e.output, e.cost), (20, 0, Some(10)));
}

#[tokio::test]
async fn gateway_streams_are_recorded_once_at_their_end() {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_SSE, "text/event-stream").await;
    mock(&gw, CHAT_PATH, 200, CHAT_SSE, "text/event-stream").await;
    let (s, body, _) = post(&gw, "/v1/messages", &tok, &msg_body(true)).await;
    assert_eq!(s, 200);
    assert!(
        body.contains("message_stop"),
        "the stream passes through untouched"
    );
    let (s, body, _) = post(&gw, "/v1/chat/completions", &tok, &chat_body(true)).await;
    assert_eq!(s, 200);
    assert!(body.contains("[DONE]"));
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let m = rows.iter().find(|r| r.model == MODEL).unwrap();
    assert_eq!((m.input, m.cache_read, m.output), (11, 6, 5));
    let c = rows.iter().find(|r| r.model == CHAT_MODEL).unwrap();
    assert_eq!((c.input, c.output), (13, 2));
}

/// S2-1: the default OpenAI-SDK streamed call (no `stream_options`) is metered because the gateway asks for usage itself, trips a
/// budget at its limit, and the caller who did not ask never sees the usage-only chunk.
#[tokio::test]
async fn a_streamed_chat_call_without_stream_options_is_metered_and_trips_a_budget_and_hides_the_usage_chunk(
) {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    mock(&gw, CHAT_PATH, 200, CHAT_SSE, "text/event-stream").await;
    let mut asked = chat_body(true);
    asked["stream_options"] = json!({"include_usage": true, "other": 1});
    for (i, (body, wants)) in [(chat_body(true), false), (asked, true)]
        .into_iter()
        .enumerate()
    {
        let (s, text, _) = post(&gw, "/v1/chat/completions", &tok, &body).await;
        assert_eq!(s, 200);
        assert_eq!(text.contains("\"completion_tokens\""), wants, "{i}: {text}");
        assert!(
            text.contains("\"delta\"") && text.ends_with("data: [DONE]\n\n"),
            "{text}"
        );
        if !wants {
            assert_eq!(
                text.matches("data:").count(),
                2,
                "content chunk and [DONE] only: {text}"
            );
        } else {
            assert_eq!(text, CHAT_SSE, "asked: passed through unchanged");
        }
    }
    let up = gw.upstream.received_requests().await.unwrap();
    let sent: Vec<Value> = up
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(sent[0]["stream_options"], json!({"include_usage": true}));
    assert_eq!(
        sent[1]["stream_options"],
        json!({"include_usage": true, "other": 1})
    );
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| (r.input, r.output) == (13, 2)),
        "{rows:?}"
    );
    // the budget now counts that spend: a limit at what was spent refuses the next call
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        30,
    )
    .await;
    let (s, text, _) = post(&gw, "/v1/chat/completions", &tok, &chat_body(true)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        2,
        "nothing went upstream"
    );
}

#[tokio::test]
async fn a_gateway_stream_without_a_usage_block_and_an_upstream_error_write_no_row_and_count_unmeasured(
) {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_SSE_NO_USAGE, "text/event-stream").await;
    mock(
        &gw,
        CHAT_PATH,
        529,
        r#"{"error":{"message":"overloaded"}}"#,
        "application/json",
    )
    .await;
    let before = usage::unmeasured_total(Source::Gateway);
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(true)).await.0,
        200
    );
    let after_stream = usage::unmeasured_total(Source::Gateway);
    assert_eq!(after_stream, before + 1, "the stream ended without usage");
    assert_eq!(
        post(&gw, "/v1/chat/completions", &tok, &chat_body(false))
            .await
            .0,
        529
    );
    assert_eq!(
        usage::unmeasured_total(Source::Gateway),
        after_stream + 1,
        "an upstream error carries no usage"
    );
    assert!(ledger(&gw.pool).await.is_empty());
}

#[tokio::test]
async fn an_exhausted_budget_refuses_every_gateway_operation_with_a_429_and_a_retry_after_before_anything_goes_upstream(
) {
    let gw = gateway(PRICES).await;
    let (user, tok) = turn_world(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    mock(&gw, CHAT_PATH, 200, CHAT_JSON, "application/json").await;
    mock(&gw, EMB_PATH, 200, EMB_JSON, "application/json").await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        5,
    )
    .await;
    spend(&gw.pool, user, None, 5).await;
    let nested = std::sync::atomic::AtomicBool::new(false);
    for (path, body) in [
        ("/v1/messages", msg_body(false)),
        ("/v1/chat/completions", chat_body(false)),
        ("/v1/embeddings", emb_body()),
        ("/v1/messages", msg_body(true)),
    ] {
        let (s, text, h) = post(&gw, path, &tok, &body).await;
        assert_eq!(s, 429, "{path}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let message = v["error"]["message"].as_str().unwrap().to_string();
        let prefix = "usage_budget_exceeded: usage budget reached (user u, month); resets at ";
        assert!(message.starts_with(prefix), "{message}");
        let at: chrono::DateTime<chrono::Utc> = message[prefix.len()..].parse().unwrap();
        assert_eq!(
            at,
            Period::Month.resets_at(chrono::Utc::now()),
            "the first of next month, UTC"
        );
        let retry: u64 = h
            .get("retry-after")
            .expect("Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=32 * 86_400).contains(&retry), "{retry}");
        let ty = v["error"]["type"].as_str().unwrap();
        assert_eq!(ty, "rate_limit_error");
        nested.store(
            message.contains("nested_budget_exceeded"),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    assert!(
        !nested.load(std::sync::atomic::Ordering::Relaxed),
        "not the nested-call budget"
    );
    assert!(
        gw.upstream.received_requests().await.unwrap().is_empty(),
        "nothing was forwarded"
    );
    // control: one more token of room and the same call goes through
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        6,
    )
    .await;
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
}

fn user_subject(name: &str) -> BudgetSubject {
    BudgetSubject::User(name.into())
}

#[tokio::test]
async fn a_channel_budget_applies_to_a_gateway_call_that_carries_the_channel_and_not_to_one_that_does_not(
) {
    let gw = gateway(PRICES).await;
    let (_user, turn_tok) = turn_world(&gw).await;
    let (svc, svc_tok) = service_token(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    budget(
        &gw.pool,
        BudgetSubject::ChannelInstance("chan".into()),
        Metric::Tokens,
        Period::Day,
        10,
    )
    .await;
    spend(&gw.pool, Uuid::new_v4(), Some("chan"), 10).await;
    let (s, text, _) = post(&gw, "/v1/messages", &turn_tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert!(
        text.contains("usage budget reached (channel chan, day)"),
        "{text}"
    );
    let (s, text, _) = post(&gw, "/v1/messages", &svc_tok, &msg_body(false)).await;
    assert_eq!(
        s, 200,
        "a service call has no channel instance, so no channel budget applies: {text}"
    );
    let rows = ledger(&gw.pool).await;
    let last = rows.last().unwrap();
    assert_eq!((last.principal, last.channel.as_deref()), (svc, None));
}

#[tokio::test]
async fn a_broken_budget_read_fails_the_gateway_open_and_a_broken_write_still_serves_the_call() {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    mock(&gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    sqlx::query("DROP TABLE usage_budget")
        .execute(&gw.pool)
        .await
        .unwrap();
    let before = usage::check_failures_total();
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 200, "{text}");
    assert!(usage::check_failures_total() > before);
    assert_eq!(
        ledger(&gw.pool).await.len(),
        1,
        "the call itself was still recorded"
    );
    sqlx::query("DROP TABLE llm_usage_daily")
        .execute(&gw.pool)
        .await
        .unwrap();
    let writes = usage::write_failures_total();
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
    assert!(usage::write_failures_total() > writes);
}

#[tokio::test]
async fn a_gateway_client_that_disconnects_mid_request_is_counted_unmeasured() {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path(MSG_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(3))
                .set_body_raw(MSG_JSON.to_string(), "application/json"),
        )
        .mount(&gw.upstream)
        .await;
    let before = usage::unmeasured_total(Source::Gateway);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let r = client
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&msg_body(false))
        .send()
        .await;
    assert!(
        r.is_err(),
        "the client gave up while the upstream was still answering"
    );
    // The dropped handler's guard counts the call, exactly once (the COUNTERS lock keeps other tests' bumps out).
    for _ in 0..100 {
        if usage::unmeasured_total(Source::Gateway) > before {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(usage::unmeasured_total(Source::Gateway), before + 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("a dropped gateway request was not counted unmeasured");
}

/// A caller that disconnects mid-stream while the stripper holds the gateway-requested usage chunk back: the call is recorded
/// exactly once, from the usage already scanned.
#[tokio::test]
async fn a_cancelled_stripped_chat_stream_records_its_scanned_usage_exactly_once() {
    use axum::{body::Body, routing::post as axum_post, Router};
    let slow = Router::new().route(
        CHAT_PATH,
        axum_post(|| async {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(CHAT_SSE_HEAD.as_bytes()));
                tokio::time::sleep(Duration::from_secs(3600)).await;
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }),
    );
    let ul = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ul.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ul, slow).await.unwrap() });
    let gw = gateway_on(PRICES, Some(base)).await;
    let (_user, tok) = turn_world(&gw).await;
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let first = tokio::time::timeout(Duration::from_secs(10), resp.chunk())
        .await
        .expect("the content chunk arrives while the upstream stays open")
        .unwrap()
        .unwrap();
    let first = String::from_utf8_lossy(&first).to_string();
    assert!(
        first.contains("\"delta\"") && !first.contains("completion_tokens"),
        "{first}"
    );
    drop(resp);
    for _ in 0..100 {
        if !ledger(&gw.pool).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let rows = ledger(&gw.pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!((rows[0].input, rows[0].output), (13, 2));
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the cancelled stream was not recorded");
}

/// A stream cut by the turn ending (D1) records the usage it already scanned, exactly once, and the permit is released.
#[tokio::test]
async fn a_stream_cut_by_the_turn_ending_records_its_scanned_usage_exactly_once() {
    use axum::{body::Body, routing::post as axum_post, Router};
    let first = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":6}}}\n\n";
    let slow = Router::new().route(
        MSG_PATH,
        axum_post(move || async move {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(first.as_bytes()));
                tokio::time::sleep(Duration::from_secs(3600)).await;
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }),
    );
    let ul = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ul.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ul, slow).await.unwrap() });
    let gw = gateway_on(PRICES, Some(base)).await;
    let (user, _t1) = turn_world(&gw).await;
    // The turn under test: its own guard, so the test can end it.
    let guard = gw
        .live
        .register("t-end", PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    let tok = gw.mint(DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: user.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t-end".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    });
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&msg_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let first = tokio::time::timeout(Duration::from_secs(10), resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    assert!(
        ledger(&gw.pool).await.is_empty(),
        "nothing is recorded while the stream is open"
    );
    drop(guard);
    let mut rest = String::new();
    while let Some(c) = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
        .await
        .expect("the cut ends the stream")
        .unwrap()
    {
        rest.push_str(&String::from_utf8_lossy(&c));
    }
    assert!(
        rest.contains("event: error") && rest.contains("turn ended"),
        "{rest:?}"
    );
    // Recorded before the client sees the end of the body, and once (a later drop of the guard adds nothing).
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].input, rows[0].cache_read, rows[0].output),
        (11, 6, 0)
    );
}

/// The chat stream cut by the turn ending records the usage it scanned (held back from the caller by the stripper) exactly once.
#[tokio::test]
async fn a_chat_stream_cut_by_the_turn_ending_records_its_scanned_usage_exactly_once() {
    use axum::{body::Body, routing::post as axum_post, Router};
    let slow = Router::new().route(
        CHAT_PATH,
        axum_post(|| async {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(CHAT_SSE_HEAD.as_bytes()));
                tokio::time::sleep(Duration::from_secs(3600)).await;
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }),
    );
    let ul = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ul.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ul, slow).await.unwrap() });
    let gw = gateway_on(PRICES, Some(base)).await;
    let (user, _t1) = turn_world(&gw).await;
    let guard = gw
        .live
        .register("t-end", PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    let claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: user.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t-end".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let tok = gw.mint(claims.clone());
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .json(&chat_body(true))
        .send()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(guard);
    let mut rest = String::new();
    while let Some(c) = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
        .await
        .expect("the cut ends the stream")
        .unwrap()
    {
        rest.push_str(&String::from_utf8_lossy(&c));
    }
    assert!(
        rest.contains("\"code\":\"turn_ended\"") && !rest.contains("completion_tokens"),
        "{rest:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].input, rows[0].output), (13, 2));
}

// ------------------------------------------------------------------------------------------------ retention

#[tokio::test]
async fn the_usage_retention_classes_delete_old_ledger_and_rollup_rows_and_skip_at_zero() {
    use kubeclaw_coordinator::retention::{run_pass_with, RetentionSettings};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let p = insert_user(&pool, "alice").await;
    let old = chrono::Utc::now() - chrono::Duration::days(100);
    let ancient = chrono::Utc::now() - chrono::Duration::days(500);
    let row = |at| {
        kubeclaw_store::usage::Row {
            principal: p.0,
            channel_instance_id: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Turn,
            via: None,
            model: MODEL.into(),
            input_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_microusd: Some(1),
        }
        .at(at)
    };
    for at in [old, ancient, chrono::Utc::now()] {
        let (r, at) = row(at);
        kubeclaw_store::usage::record_at(&pool, &r, Some(at))
            .await
            .unwrap();
    }
    let off = RetentionSettings {
        audit_days: 0,
        outbox_days: 0,
        task_result_days: 0,
        agent_run_days: 0,
        turn_days: 0,
        usage_days: 0,
        usage_daily_days: 0,
        conversation_days: 0,
        egress_event_days: 0,
    };
    let r = run_pass_with(&pool, &off, 100, 5).await;
    assert_eq!(
        (r.deleted("usage"), r.deleted("usage_daily")),
        (0, 0),
        "0 keeps forever"
    );
    let r = run_pass_with(
        &pool,
        &RetentionSettings {
            usage_days: 90,
            usage_daily_days: 400,
            ..off
        },
        100,
        5,
    )
    .await;
    assert_eq!(
        (r.deleted("usage"), r.deleted("usage_daily")),
        (2, 1),
        "ledger: 100 and 500 days old; rollup: only the 500 day old"
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_usage")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
}

#[tokio::test]
async fn routed_models_are_callable_and_an_unpriced_one_is_listed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let st = UsageSettings {
        prices: ModelPrices::parse(PRICES).unwrap(),
        deployment_models: vec![MODEL.to_string()],
    }
    .with_models([
        "routed-priced".to_string(),
        MODEL.to_string(),
        "routed-unpriced".to_string(),
        "routed-priced".to_string(),
    ]);
    assert_eq!(
        st.deployment_models,
        [MODEL, "routed-priced", "routed-unpriced"],
        "appended in order, deduplicated"
    );
    assert_eq!(
        st.callable_models(&pool).await.unwrap(),
        [MODEL, "routed-priced", "routed-unpriced"]
    );
    assert_eq!(
        st.unpriced_models(&pool).await.unwrap(),
        ["routed-priced", "routed-unpriced"],
        "only test-model has a price here"
    );
    let st = UsageSettings {
        prices: ModelPrices::parse("routed-priced=1,2,0,0;test-model=1,1,0,0").unwrap(),
        ..st
    };
    assert_eq!(
        st.unpriced_models(&pool).await.unwrap(),
        ["routed-unpriced"]
    );
}

/// `Row` plus a timestamp, for the retention test.
trait At {
    fn at(
        self,
        at: chrono::DateTime<chrono::Utc>,
    ) -> (kubeclaw_store::usage::Row, chrono::DateTime<chrono::Utc>);
}
impl At for kubeclaw_store::usage::Row {
    fn at(
        self,
        at: chrono::DateTime<chrono::Utc>,
    ) -> (kubeclaw_store::usage::Row, chrono::DateTime<chrono::Utc>) {
        (self, at)
    }
}

// ------------------------------------------------------------------------------------------------ reservations (D11)

/// An upstream that holds every `/v1/messages` call open until the test adds permits to `gate`, and counts the calls it received.
struct Held {
    hits: std::sync::atomic::AtomicUsize,
    gate: tokio::sync::Semaphore,
}

async fn held_upstream() -> (String, Arc<Held>) {
    use axum::{routing::post as axum_post, Router};
    let held = Arc::new(Held {
        hits: Default::default(),
        gate: tokio::sync::Semaphore::new(0),
    });
    let h = held.clone();
    let app = Router::new().route(
        MSG_PATH,
        axum_post(move || {
            let h = h.clone();
            async move {
                h.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                h.gate.acquire().await.unwrap().forget();
                axum::response::Response::builder()
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(MSG_JSON))
                    .unwrap()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, held)
}

impl Held {
    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn wait_hits(&self, n: usize) {
        for _ in 0..200 {
            if self.hits() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the upstream saw {} calls, wanted {n}", self.hits());
    }
}

/// What the gateway holds in flight for a scope.
fn held(gw: &Gw, kind: kubeclaw_store::usage::SubjectKind, label: &str) -> usage::Reserved {
    gw.state.reservations.held(kind, label)
}

/// Waits (bounded) until `what` holds for the scope's reservation.
async fn held_until(
    gw: &Gw,
    kind: kubeclaw_store::usage::SubjectKind,
    label: &str,
    what: impl Fn(usage::Reserved) -> bool,
) -> usage::Reserved {
    for _ in 0..200 {
        let h = held(gw, kind, label);
        if what(h) {
            return h;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "the reservation of {label} never reached the expected state: {:?}",
        held(gw, kind, label)
    );
}

/// The token estimate of `msg_body(stream)`: `max_tokens` 10 plus `ceil(body bytes / 4)`.
fn msg_estimate(stream: bool) -> i64 {
    10 + (serde_json::to_vec(&msg_body(stream)).unwrap().len() as i64 + 3) / 4
}

use kubeclaw_store::usage::SubjectKind;

#[tokio::test]
async fn concurrent_gateway_calls_never_overshoot_a_budget_that_fits_fewer_worst_cases() {
    let (base, held_up) = held_upstream().await;
    let gw = gateway_on(PRICES, Some(base)).await;
    let (_user, tok) = turn_world(&gw).await;
    let est = msg_estimate(false);
    // spent + the others' reservations < limit admits a call: with a limit of 2.5 worst cases, the third call sees 2 others (2 < 2.5)
    // and the fourth sees 3 (3 >= 2.5), so exactly 3 of the 8 are admitted.
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        est * 5 / 2,
    )
    .await;
    let tok = Arc::new(tok);
    let gw = Arc::new(gw);
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let (gw, tok) = (gw.clone(), tok.clone());
            tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
        })
        .collect();
    held_up.wait_hits(3).await;
    // The refused five answer at once; the admitted three are still open on the upstream.
    for _ in 0..200 {
        if calls.iter().filter(|c| c.is_finished()).count() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(calls.iter().filter(|c| c.is_finished()).count(), 5);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        held_up.hits(),
        3,
        "only the allowed number reached the upstream"
    );
    assert_eq!(
        held(&gw, SubjectKind::User, "u").tokens,
        3 * est,
        "each admitted call holds its worst case"
    );
    held_up.gate.add_permits(8);
    let mut statuses = Vec::new();
    for c in calls {
        let (s, text, h) = c.await.unwrap();
        if s == 429 {
            assert!(
                text.contains("usage budget reached (user u, month)"),
                "{text}"
            );
            assert!(h.get("retry-after").is_some());
        }
        statuses.push(s);
    }
    statuses.sort();
    assert_eq!(statuses, [200, 200, 200, 429, 429, 429, 429, 429]);
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
    assert_eq!(held_up.hits(), 3);
}

#[tokio::test]
async fn a_first_call_with_a_budget_smaller_than_one_worst_case_still_runs() {
    let (base, held_up) = held_upstream().await;
    let gw = Arc::new(gateway_on(PRICES, Some(base)).await);
    let (_user, tok) = turn_world(&gw).await;
    let est = msg_estimate(false);
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        est / 2,
    )
    .await;
    let first = {
        let (gw, tok) = (gw.clone(), tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
    };
    held_up.wait_hits(1).await;
    // While the first holds its reservation, a second is refused: the others' worst case alone uses up the budget.
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(held_up.hits(), 1);
    held_up.gate.add_permits(1);
    assert_eq!(first.await.unwrap().0, 200);
}

#[tokio::test]
async fn the_reservation_is_released_on_success_and_on_an_upstream_error() {
    let gw = gateway(PRICES).await;
    let (_user, tok) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        1_000_000,
    )
    .await;
    mock(&gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
    gw.upstream.reset().await;
    mock(
        &gw,
        MSG_PATH,
        500,
        r#"{"error":"boom"}"#,
        "application/json",
    )
    .await;
    let (s, _, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_ne!(s, 200, "an upstream error is not served as a success");
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
}

#[tokio::test]
async fn the_reservation_is_released_when_the_client_drops_the_call() {
    let (base, held_up) = held_upstream().await;
    let gw = gateway_on(PRICES, Some(base)).await;
    let (_user, tok) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        1_000_000,
    )
    .await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .unwrap();
    let call = client
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&msg_body(false))
        .send();
    let peek = async {
        held_up.wait_hits(1).await;
        held_until(&gw, SubjectKind::User, "u", |h| h.tokens > 0).await
    };
    let (r, during) = tokio::join!(call, peek);
    assert!(
        r.is_err(),
        "the client gave up while the upstream held the call"
    );
    assert_eq!(during.tokens, msg_estimate(false));
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
    held_up.gate.add_permits(1);
}

#[tokio::test]
async fn a_stream_holds_its_reservation_until_it_ends_and_a_turn_end_cut_releases_it() {
    use axum::{body::Body, routing::post as axum_post, Router};
    let first = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":6}}}\n\n";
    let slow = Router::new().route(
        MSG_PATH,
        axum_post(move || async move {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(first.as_bytes()));
                tokio::time::sleep(Duration::from_secs(3600)).await;
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }),
    );
    let ul = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ul.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ul, slow).await.unwrap() });
    let gw = gateway_on(PRICES, Some(base)).await;
    let (user, _t1) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        1_000_000,
    )
    .await;
    let guard = gw
        .live
        .register("t-end", PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    let tok = gw.mint(DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: user.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t-end".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    });
    let mut resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&msg_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    tokio::time::timeout(Duration::from_secs(10), resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        held(&gw, SubjectKind::User, "u").tokens,
        msg_estimate(true),
        "the open stream still holds its worst case"
    );
    drop(guard);
    while tokio::time::timeout(Duration::from_secs(5), resp.chunk())
        .await
        .expect("the cut ends the stream")
        .unwrap()
        .is_some()
    {}
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
}

#[tokio::test]
async fn group_and_channel_scopes_are_reserved_and_either_one_refuses() {
    let (base, held_up) = held_upstream().await;
    let gw = Arc::new(gateway_on(PRICES, Some(base)).await);
    let (user, tok) = turn_world(&gw).await;
    let (_svc, svc_tok) = service_token(&gw).await;
    let est = msg_estimate(false);
    group_with(&gw.pool, "eng", &[PrincipalId(user)]).await;
    // No user budget: only the group (room for 1.5 worst cases) and the channel (room for 3) apply.
    budget(
        &gw.pool,
        BudgetSubject::Group("eng".into()),
        Metric::Tokens,
        Period::Month,
        est * 3 / 2,
    )
    .await;
    budget(
        &gw.pool,
        BudgetSubject::ChannelInstance("chan".into()),
        Metric::Tokens,
        Period::Day,
        est * 5 / 2,
    )
    .await;
    let first = {
        let (gw, tok) = (gw.clone(), tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
    };
    held_up.wait_hits(1).await;
    for (kind, label) in [
        (SubjectKind::Group, "eng"),
        (SubjectKind::ChannelInstance, "chan"),
    ] {
        assert_eq!(held(&gw, kind, label).tokens, est, "{label}");
    }
    assert_eq!(
        held(&gw, SubjectKind::User, "u"),
        usage::Reserved::default(),
        "a scope without a budget reserves nothing"
    );
    // A second call is admitted (1 other < 1.5); it holds the group at 2 worst cases, so a third is refused by the group while the
    // channel (2 < 2.5) alone would still admit it.
    let second = {
        let (gw, tok) = (gw.clone(), tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
    };
    held_up.wait_hits(2).await;
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert!(
        text.contains("usage budget reached (group eng, month)"),
        "{text}"
    );
    assert_eq!(
        held_up.hits(),
        2,
        "a refused call reserves nothing and goes nowhere"
    );
    assert_eq!(held(&gw, SubjectKind::Group, "eng").tokens, 2 * est);
    // The service call has no channel and no group: neither budget applies to it.
    let svc = {
        let (gw, svc_tok) = (gw.clone(), svc_tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &svc_tok, &msg_body(false)).await })
    };
    held_up.wait_hits(3).await;
    held_up.gate.add_permits(3);
    for c in [first, second, svc] {
        assert_eq!(c.await.unwrap().0, 200);
    }
    held_until(&gw, SubjectKind::Group, "eng", |h| {
        h == usage::Reserved::default()
    })
    .await;
    held_until(&gw, SubjectKind::ChannelInstance, "chan", |h| {
        h == usage::Reserved::default()
    })
    .await;
}

#[tokio::test]
async fn a_channel_budget_alone_refuses_a_second_call_on_the_channel() {
    let (base, held_up) = held_upstream().await;
    let gw = Arc::new(gateway_on(PRICES, Some(base)).await);
    let (_user, tok) = turn_world(&gw).await;
    let est = msg_estimate(false);
    budget(
        &gw.pool,
        BudgetSubject::ChannelInstance("chan".into()),
        Metric::Tokens,
        Period::Day,
        est,
    )
    .await;
    let first = {
        let (gw, tok) = (gw.clone(), tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
    };
    held_up.wait_hits(1).await;
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert!(
        text.contains("usage budget reached (channel chan, day)"),
        "{text}"
    );
    held_up.gate.add_permits(1);
    assert_eq!(first.await.unwrap().0, 200);
}

#[tokio::test]
async fn an_unpriced_model_reserves_no_cost_so_a_cost_budget_does_not_see_in_flight_calls() {
    // Unpriced: a cost budget never sees the in-flight call, so two concurrent calls both run.
    let (base, held_up) = held_upstream().await;
    let gw = Arc::new(gateway_on("", Some(base)).await);
    let (_user, tok) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::CostUsd,
        Period::Month,
        1,
    )
    .await;
    let calls: Vec<_> = (0..2)
        .map(|_| {
            let (gw, tok) = (gw.clone(), tok.clone());
            tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
        })
        .collect();
    held_up.wait_hits(2).await;
    assert_eq!(held(&gw, SubjectKind::User, "u").cost_microusd, 0);
    held_up.gate.add_permits(2);
    for c in calls {
        assert_eq!(c.await.unwrap().0, 200);
    }
}

#[tokio::test]
async fn a_priced_model_reserves_its_worst_case_cost() {
    // test-model: input 1, output 2 micro-USD per token, so the worst case is in * 1 + 10 * 2.
    let (base, held_up) = held_upstream().await;
    let gw = Arc::new(gateway_on(PRICES, Some(base)).await);
    let (_user, tok) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::CostUsd,
        Period::Month,
        1_000_000_000,
    )
    .await;
    let first = {
        let (gw, tok) = (gw.clone(), tok.clone());
        tokio::spawn(async move { post(&gw, "/v1/messages", &tok, &msg_body(false)).await })
    };
    held_up.wait_hits(1).await;
    let input = msg_estimate(false) - 10;
    // The prices are USD per million tokens, i.e. micro-USD per token: input * 1 + 10 * 2.
    assert_eq!(held(&gw, SubjectKind::User, "u").cost_microusd, input + 20);
    held_up.gate.add_permits(1);
    assert_eq!(first.await.unwrap().0, 200);
}

#[tokio::test]
async fn a_non_streaming_call_cut_by_the_turn_ending_releases_its_reservation() {
    let (base, held_up) = held_upstream().await;
    let gw = gateway_on(PRICES, Some(base)).await;
    let (user, _t1) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        1_000_000,
    )
    .await;
    let guard = gw
        .live
        .register("t-end", PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    let tok = gw.mint(DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: user.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t-end".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    });
    let call = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&msg_body(false))
        .send();
    let cut = async {
        held_up.wait_hits(1).await;
        let during = held_until(&gw, SubjectKind::User, "u", |h| h.tokens > 0).await;
        drop(guard);
        during
    };
    let (r, during) = tokio::join!(call, cut);
    assert_eq!(during.tokens, msg_estimate(false));
    assert_eq!(
        r.unwrap().status().as_u16(),
        401,
        "the turn ended under the call"
    );
    held_until(&gw, SubjectKind::User, "u", |h| {
        h == usage::Reserved::default()
    })
    .await;
    held_up.gate.add_permits(1);
}

#[tokio::test]
async fn a_failing_budget_read_inserts_no_reservation() {
    let (base, held_up) = held_upstream().await;
    let gw = gateway_on(PRICES, Some(base)).await;
    let (_user, tok) = turn_world(&gw).await;
    sqlx::query("DROP TABLE usage_budget")
        .execute(&gw.pool)
        .await
        .unwrap();
    let body = msg_body(false);
    let call = post(&gw, "/v1/messages", &tok, &body);
    let peek = async {
        held_up.wait_hits(1).await;
        for (kind, label) in [
            (SubjectKind::User, "u"),
            (SubjectKind::ChannelInstance, "chan"),
        ] {
            assert_eq!(
                held(&gw, kind, label),
                usage::Reserved::default(),
                "{label}"
            );
        }
        held_up.gate.add_permits(1);
    };
    let ((s, text, _), ()) = tokio::join!(call, peek);
    assert_eq!(s, 200, "{text}");
}

async fn budgeted_root(pool: &PgPool, principal: PrincipalId) -> Uuid {
    use kubeclaw_store::task::{self, CreateOutcome, NewTask, MAX_RUNNING_TASKS_PER_PRINCIPAL};
    use kubeclaw_store::task_budget::TaskBudgetValues;
    kubeclaw_test_support::fixtures::insert_channel(pool, "chan-tb", "none").await;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, "chan-tb", "c1")
        .await
        .unwrap();
    let nt = NewTask {
        scope_from: None,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: "e1",
        principal,
        channel_instance: "chan-tb",
        conversation_ref: "c1",
        conversation_id: conv.0,
        origin_turn_id: "turn-1",
        description: "scan",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
        budget: Some(TaskBudgetValues {
            tokens: Some(1_000_000),
            cost_microusd: Some(1_000_000),
        }),
        max_running_per_principal: MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    match task::create_task(pool, &nt).await.unwrap() {
        CreateOutcome::Created(r) => r.id.0,
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn the_recorder_adds_to_the_root_row_for_a_tree_context_and_not_otherwise() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let root = budgeted_root(&pool, alice).await;
    let st = settings(PRICES);
    let m = usage::Measured {
        model: MODEL.into(),
        split: usage::Split {
            uncached_input: 5,
            cache_creation: 2,
            cache_read: 3,
            output: 4,
        },
    };
    let spent = |pool: PgPool| async move {
        let r = kubeclaw_store::task_budget::read_spend(&pool, root)
            .await
            .unwrap()
            .unwrap();
        (r.spent_tokens, r.spent_cost_microusd)
    };
    usage::record(&pool, &st, &guard_ctx(alice.0, Source::Turn), &m).await;
    assert_eq!(
        spent(pool.clone()).await,
        (0, 0),
        "no tree: no counter write"
    );
    let ctx = usage::UsageContext {
        tree: Some(root),
        ..guard_ctx(alice.0, Source::Turn)
    };
    usage::record(&pool, &st, &ctx, &m).await;
    let cost = st.prices.cost_microusd(MODEL, &m.split).unwrap();
    assert_eq!(spent(pool.clone()).await, (14, cost));
    // the counter runs when the ledger write fails
    sqlx::query("ALTER TABLE llm_usage RENAME TO llm_usage_x")
        .execute(&pool)
        .await
        .unwrap();
    usage::record(&pool, &st, &ctx, &m).await;
    assert_eq!(spent(pool.clone()).await, (28, 2 * cost));
}

#[tokio::test]
async fn a_counter_write_for_a_deleted_task_is_not_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let st = settings(PRICES);
    let before = kubeclaw_coordinator::task_budget::RECORD_FAILURES.get();
    let ctx = usage::UsageContext {
        tree: Some(Uuid::new_v4()),
        ..guard_ctx(alice.0, Source::Turn)
    };
    let m = usage::Measured {
        model: MODEL.into(),
        split: usage::Split {
            uncached_input: 1,
            cache_creation: 0,
            cache_read: 0,
            output: 1,
        },
    };
    usage::record(&pool, &st, &ctx, &m).await;
    assert_eq!(
        kubeclaw_coordinator::task_budget::RECORD_FAILURES.get(),
        before
    );
}

// ------------------------------------------------------------------------------------------------ usage reported in message_delta

/// The reference fake LLM served in-process; its `USAGE_IN_DELTA` directive streams zeros in `message_start.usage` and the real
/// counts only in `message_delta.usage`, as some Anthropic-compatible servers do.
async fn fake_llm_base() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, fake_llm::app()).await.unwrap() });
    url
}

const DELTA_CACHE: i64 =
    (fake_llm::USAGE_IN_DELTA_CACHE_CREATION + fake_llm::USAGE_IN_DELTA_CACHE_READ) as i64;

#[tokio::test]
async fn a_turn_whose_stream_reports_usage_only_in_message_delta_records_the_real_counts() {
    let provider = Arc::new(
        kubeclaw_coordinator::llm::AnthropicProvider::new(fake_llm_base().await)
            .with_keyring(KeyRing::generate("k1")),
    );
    let w = world(provider, PRICES).await;
    budget(&w.pool, user("alice"), Metric::Tokens, Period::Day, 100).await;
    turn(&w, "room", "USAGE_IN_DELTA PAD_TOKENS:400").await;
    assert!(w.sink.last_end().error.is_none(), "{:?}", w.sink.last_end());
    let rows = ledger(&w.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert!(r.input > 400, "the delta's input count, not 0: {r:?}");
    assert_eq!(
        (r.cache_creation, r.cache_read, r.output),
        (
            i64::from(fake_llm::USAGE_IN_DELTA_CACHE_CREATION),
            i64::from(fake_llm::USAGE_IN_DELTA_CACHE_READ),
            i64::from(fake_llm::USAGE_IN_DELTA_OUTPUT)
        ),
        "{r:?}"
    );
    // Priced on the corrected split: input * 1 + output 13 * 2 + cache write 30 * 0.5 + cache read 20 * 0.1.
    assert_eq!(r.cost, Some(r.input + 26 + 15 + 2), "{r:?}");
    // The measured prompt size the context window works from is the delta's too.
    let measured: Option<i32> =
        sqlx::query_scalar("SELECT prompt_tokens FROM message WHERE role = 'assistant'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(measured.map(i64::from), Some(r.input + DELTA_CACHE));
    // The token budget saw the real counts: 100 tokens are used up, so the next turn is refused.
    turn(&w, "room", "USAGE_IN_DELTA again").await;
    refusal_pattern(
        &w.sink.last_end().error.expect("refusal text"),
        "user alice",
        "day",
    );
}

#[tokio::test]
async fn a_gateway_stream_that_reports_usage_only_in_message_delta_records_the_real_counts() {
    let gw = gateway_on(PRICES, Some(fake_llm_base().await)).await;
    let (_user, tok) = turn_world(&gw).await;
    budget(
        &gw.pool,
        user_subject("u"),
        Metric::Tokens,
        Period::Month,
        50,
    )
    .await;
    // One message plus 434 padding tokens: the fake reports 435 input tokens.
    let body = json!({"model": MODEL, "max_tokens": 10, "stream": true,
        "messages": [{"role": "user", "content": "USAGE_IN_DELTA PAD_TOKENS:434"}]});
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &body).await;
    assert_eq!(s, 200, "{text}");
    assert!(
        text.contains("\"input_tokens\":0"),
        "message_start reports zeros: {text}"
    );
    let rows = ledger(&gw.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!(
        (r.input, r.cache_creation, r.cache_read, r.output),
        (
            435,
            i64::from(fake_llm::USAGE_IN_DELTA_CACHE_CREATION),
            i64::from(fake_llm::USAGE_IN_DELTA_CACHE_READ),
            i64::from(fake_llm::USAGE_IN_DELTA_OUTPUT)
        ),
        "{r:?}"
    );
    assert_eq!(
        r.cost,
        Some(435 + 26 + 15 + 2),
        "priced on the corrected split: {r:?}"
    );
    // The token budget saw the real counts: 50 tokens are used up, so the next call is refused.
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &body).await;
    assert_eq!(s, 429, "{text}");
}

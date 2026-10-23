//! Guard hooks through a real `run_turn` (docs/specs/2026-10-22-v2-guard-hooks.md 5-8): real Postgres, `FakeLlm`, `FakeCapability`
//! answering per (endpoint, tool). Capabilities: `mail` (tool `peek`) and any number of guards `ga`, `gb`, ... each at
//! `http://<name>.test/mcp`, granted to alice on `chan-1` unless a spec says otherwise.
#![allow(dead_code)] // the harness is shared with later guard-hook test groups
mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{done, grant_both, insert_user, rich_deps, turn_ctx, RecordingSink};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, McpTool, RouteOutcome, TurnDeps};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const PRE: &str = "kubeclaw.on_turn_pre";
const POST: &str = "kubeclaw.on_turn_post";

pub struct GuardSpec {
    pub name: &'static str,
    pub hooks: &'static [&'static str],
    pub hook_config: Value,
    pub granted: bool,
}

pub struct W {
    pub pool: PgPool,
    pub _g: kubeclaw_test_support::Guard,
    pub alice: PrincipalId,
    pub sink: Arc<RecordingSink>,
    pub cap: Arc<FakeCapability>,
    pub llm: Arc<FakeLlm>,
    pub deps: Arc<TurnDeps>,
}

pub fn ep(name: &str) -> String {
    format!("http://{name}.test/mcp")
}
pub fn ok(content: Value) -> CallResult {
    CallResult {
        content,
        is_error: false,
    }
}
pub fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
pub fn peek_tool() -> McpTool {
    McpTool {
        name: "peek".into(),
        description: "d".into(),
        input_schema: json!({"type": "object"}),
    }
}

/// alice on `chan-1` with capability `mail` plus the given guards (seeded, `hook_config` set, granted per spec). `cap` carries the
/// per-endpoint guard answers and mail's canned results; `tweak` edits the `TurnDeps` (builtins, jobs) before it is shared.
pub async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    guards: &[GuardSpec],
    cap: FakeCapability,
    tweak: impl FnOnce(&mut TurnDeps),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    common::insert_channel(&pool, CHAN).await;
    common::seed_capability(&pool, "mail", &ep("mail"), &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    for s in guards {
        common::seed_capability(&pool, s.name, &ep(s.name), s.hooks).await;
        sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
            .bind(s.name)
            .bind(&s.hook_config)
            .execute(&pool)
            .await
            .unwrap();
        if s.granted {
            grant_both(&pool, &alice, CHAN, &format!("capability:{}", s.name)).await;
        }
    }
    let cap = Arc::new(cap);
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    tweak(&mut d);
    W {
        pool,
        _g: g,
        alice,
        sink,
        cap,
        llm,
        deps: Arc::new(d),
    }
}

pub async fn world(script: Vec<Vec<StreamEvent>>, guards: &[GuardSpec], cap: FakeCapability) -> W {
    world_with(script, guards, cap, |_| {}).await
}

/// One inbound turn in conversation `conv`; the turn id is `turn`.
pub async fn say(w: &W, conv: &str, turn: &str, msg: &str) -> anyhow::Result<RouteOutcome> {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.turn_id = TurnId(turn.to_string());
    ctx.native_identity = Some("alice-native".to_string());
    run_turn(&w.deps, ctx, Some(msg.to_string()), Vec::new()).await
}

/// The conversation's persisted rows as (role, content text), in order.
pub async fn rows(w: &W, conv: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT m.role, m.content::text FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 ORDER BY m.id",
    )
    .bind(CHAN)
    .bind(conv)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

pub async fn guard_audit(
    w: &W,
) -> Vec<(
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
)> {
    sqlx::query_as(
        "SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

/// The arguments every call to `endpoint` received (`FakeCapability::arguments` is (endpoint, arguments) in call order).
pub fn args_to(w: &W, endpoint: &str) -> Vec<Value> {
    w.cap
        .arguments()
        .into_iter()
        .filter(|(e, _)| e == endpoint)
        .map(|(_, a)| a)
        .collect()
}

fn deny_cap(msg: &str) -> FakeCapability {
    FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        &ep("ga"),
        PRE,
        ok(json!([])),
        Some(json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": msg})),
    )
}

#[tokio::test]
async fn a_denied_message_is_not_persisted_not_shown_and_on_turn_post_gets_no_text() {
    let guards = [GuardSpec {
        name: "ga",
        hooks: &[PRE, POST],
        hook_config: json!({PRE: {"include_text": true}, POST: {"include_text": true}}),
        granted: true,
    }];
    let cap = deny_cap("not allowed").with_endpoint_answer(&ep("ga"), POST, ok(json!([])), None);
    let w = world(vec![done()], &guards, cap).await;
    let log = common::shared_log_buf();
    let out = say(&w, "c1", "t-1", "VETO-ME secret words").await.unwrap();
    assert_eq!(
        out,
        RouteOutcome::Delivered,
        "run_turn itself still ends with a terminal message"
    );
    let end = w.sink.last_end();
    assert_eq!(
        (end.text.as_str(), end.error.as_deref()),
        ("", Some("ga: not allowed")),
        "wire text <cap>: <message>"
    );
    assert!(
        rows(&w, "c1").await.is_empty(),
        "nothing persisted for a vetoed message"
    );
    assert!(w.llm.requests().is_empty(), "the model never ran");
    // the guard DID receive the text (include_text) in on_turn_pre, but on_turn_post gets none after the verdict
    let to_ga = args_to(&w, &ep("ga"));
    assert_eq!(to_ga[0]["text"], "VETO-ME secret words");
    assert_eq!(
        to_ga[1],
        json!({"turn_kind": "inbound", "outcome": "refused"}),
        "no text, no reply after a guard deny"
    );
    // audit: one row, no message text
    let audit = guard_audit(&w).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(
        (
            audit[0].0.as_str(),
            audit[0].1.as_str(),
            audit[0].2.as_str(),
            audit[0].3.as_str()
        ),
        ("guard:ga", "invoke", "deny", "turn_denied")
    );
    assert_eq!(
        (audit[0].4.as_deref(), audit[0].5.as_deref()),
        (Some("t-1"), Some("channel:chan-1"))
    );
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logs.contains("turn finished") && logs.contains("t-1"),
        "positive control: this turn's log lines are captured"
    );
    assert!(
        !logs.contains("VETO-ME") && !logs.contains("secret words"),
        "the vetoed text never reaches the logs"
    );
}

#[tokio::test]
async fn a_vetoed_first_message_leaves_first_turn_true_and_the_model_never_sees_the_text() {
    // ga denies; gb is a non-denying recorder (no include_text) so its args show first_turn on every turn
    let guards = [
        GuardSpec {
            name: "ga",
            hooks: &[PRE],
            hook_config: json!({PRE: {"include_text": true}}),
            granted: true,
        },
        GuardSpec {
            name: "gb",
            hooks: &[PRE],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let cap = deny_cap("no").with_endpoint_answer(&ep("gb"), PRE, ok(json!([])), None);
    let w = world(vec![done(), done()], &guards, cap).await;
    say(&w, "c1", "t-1", "VETO-ME first words").await.unwrap();
    // turn 2 (ga switched off): the conversation is still empty, so it is still the first turn
    sqlx::query("UPDATE capability_manifest SET hooks = '{}' WHERE name = 'ga'")
        .execute(&w.pool)
        .await
        .unwrap();
    say(&w, "c1", "t-2", "second try").await.unwrap();
    say(&w, "c1", "t-3", "third").await.unwrap();
    let gb = args_to(&w, &ep("gb"));
    let firsts: Vec<bool> = gb
        .iter()
        .map(|a| a["first_turn"].as_bool().unwrap())
        .collect();
    assert_eq!(
        firsts,
        vec![true, true, false],
        "the vetoed message did not use up the first turn: {gb:?}"
    );
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        !format!("{reqs:?}").contains("VETO-ME"),
        "no later request carries the vetoed text (CompletionRequest is Debug, not Serialize)"
    );
    let user_rows: Vec<String> = rows(&w, "c1")
        .await
        .into_iter()
        .filter(|r| r.0 == "user")
        .map(|r| r.1)
        .collect();
    assert_eq!(
        user_rows,
        vec!["\"second try\"".to_string(), "\"third\"".to_string()]
    );
}

#[tokio::test]
async fn a_closed_failure_persists_no_row_and_ends_failed_an_open_failure_persists_it() {
    for (policy, persisted) in [("closed", false), ("open", true)] {
        let guards = [GuardSpec {
            name: "ga",
            hooks: &[PRE, POST],
            hook_config: json!({PRE: {"on_error": policy}, POST: {"include_text": true}}),
            granted: true,
        }];
        // no canned pre answer -> transport error; the post hook answers ok
        let cap = FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
            &ep("ga"),
            POST,
            ok(json!([])),
            None,
        );
        let w = world(vec![done()], &guards, cap).await;
        say(&w, "c1", "t-1", "hello").await.unwrap();
        let user_rows = rows(&w, "c1")
            .await
            .into_iter()
            .filter(|r| r.0 == "user")
            .count();
        assert_eq!(user_rows, usize::from(persisted), "{policy}");
        let end = w.sink.last_end();
        let post: Vec<Value> = args_to(&w, &ep("ga"))
            .into_iter()
            .filter(|a| a.get("outcome").is_some())
            .collect();
        if persisted {
            assert_eq!(end.error, None);
            assert_eq!(post[0]["outcome"], "completed");
        } else {
            assert_eq!(end.error.as_deref(), Some("ga: guard unavailable"));
            assert_eq!(
                post,
                vec![json!({"turn_kind": "inbound", "outcome": "failed"})],
                "no text/reply after a closed guard failure"
            );
            assert_eq!(guard_audit(&w).await[0].3, "turn_guard_failed");
        }
    }
}

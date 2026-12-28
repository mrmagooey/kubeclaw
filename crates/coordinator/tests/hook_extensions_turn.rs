//! Reply hooks (docs/specs/2026-10-23-v2-hook-extensions.md): the plan, the phase and covered turns through a real `run_turn`:
//! real Postgres, `FakeLlm`, `FakeCapability` answering per (endpoint, tool). Capabilities: `mail` (tool `peek`) and any number of
//! guards `ga`, `gb`, ... each at `http://<name>.test/mcp`, granted to alice on `chan-1` unless a spec says otherwise.
#![allow(dead_code)] // the harness is shared by the plan tests here and the turn-level tests below
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{done, grant_both, insert_user, rich_deps, turn_ctx};
use kubeclaw_coordinator::capability::{CallContext, CallOutcome, UserCredentialToken};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::context::SUMMARIZE_SYSTEM_PROMPT;
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Entered, Owner, SlotKey, TurnControl,
};
use kubeclaw_coordinator::turn::hooks::{
    reply_hooks_in_scope, run_turn_reply_hooks, run_turn_reply_hooks_rich, turn_reply_args,
    GuardAuthz, ReplyPlan, ReplyRich, ReplyVerdict, MAX_INLINE_CONTENT_BYTES,
};
use kubeclaw_coordinator::turn::reply_rich::RichReview;
use kubeclaw_coordinator::turn::rich::{normalize_tool_content, TurnRichState};
use kubeclaw_coordinator::turn::{
    run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps, TurnKind,
};
use kubeclaw_coordinator::turn::{TURN_CANCELLED_CODE, TURN_ERROR_MESSAGE, TURN_TIMED_OUT_CODE};
use kubeclaw_coordinator::{CallResult, CapabilityClient, FakeCapability, McpTool, RouteOutcome};
use kubeclaw_store::PrincipalId;
use kubeclaw_broker::DelegationMode;
use serde_json::{json, Value};
use sqlx::PgPool;

pub const CHAN: &str = "chan-1";
pub const REPLY: &str = "kubeclaw.on_turn_reply";
pub const PRE: &str = "kubeclaw.on_turn_pre";
pub const POST: &str = "kubeclaw.on_turn_post";

/// What a turn did on the wire, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Ev {
    Start,
    Chunk(String),
    Presence(bool),
    End {
        text: String,
        error: Option<String>,
        code: Option<String>,
        rich: OutboundRich,
    },
}

/// An `OutboundSink` that records Start, every chunk, presence frames and the End, in order.
pub struct EventSink {
    events: Mutex<Vec<Ev>>,
    presence: bool,
}
impl EventSink {
    pub fn new(presence: bool) -> Self {
        EventSink {
            events: Mutex::new(Vec::new()),
            presence,
        }
    }
    pub fn events(&self) -> Vec<Ev> {
        self.events.lock().unwrap().clone()
    }
    pub fn chunks(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|e| if let Ev::Chunk(c) = e { Some(c) } else { None })
            .collect()
    }
    /// `(text, error, code, rich)` of the last End.
    pub fn last_end(&self) -> (String, Option<String>, Option<String>, OutboundRich) {
        match self
            .events()
            .into_iter()
            .rev()
            .find(|e| matches!(e, Ev::End { .. }))
        {
            Some(Ev::End {
                text,
                error,
                code,
                rich,
            }) => (text, error, code, rich),
            _ => panic!("the turn never reached send_end"),
        }
    }
    fn push(&self, e: Ev) {
        self.events.lock().unwrap().push(e);
    }
}
#[async_trait::async_trait]
impl OutboundSink for EventSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    fn presence_enabled(&self, _turn_id: &str) -> bool {
        self.presence
    }
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        self.push(Ev::Start);
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, d: &str) -> anyhow::Result<()> {
        self.push(Ev::Chunk(d.to_string()));
        Ok(())
    }
    async fn send_presence(&self, _turn_id: &str, typing: bool) -> anyhow::Result<()> {
        self.push(Ev::Presence(typing));
        Ok(())
    }
    async fn send_end(
        &self,
        _turn_id: &str,
        text: &str,
        error: Option<String>,
        rich: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.push(Ev::End {
            text: text.into(),
            error,
            code: None,
            rich,
        });
        Ok(RouteOutcome::Delivered)
    }
    async fn send_end_coded(
        &self,
        _turn_id: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<RouteOutcome> {
        self.push(Ev::End {
            text: String::new(),
            error: Some(message.into()),
            code: Some(code.into()),
            rich: OutboundRich::default(),
        });
        Ok(RouteOutcome::Delivered)
    }
}

/// A capability client that can run SQL the first time the model's `peek` tool is called (a mid-turn change) and records the
/// conversation's message rows each time a reply hook is called (what a hook could read from history).
pub struct Probe {
    pub inner: Arc<FakeCapability>,
    pub pool: std::sync::OnceLock<PgPool>,
    pub sql_on_peek: Mutex<Vec<String>>,
    pub history_at_reply: Mutex<Vec<Vec<(String, String)>>>,
}
impl Probe {
    pub fn new(inner: Arc<FakeCapability>) -> Arc<Probe> {
        Arc::new(Probe {
            inner,
            pool: std::sync::OnceLock::new(),
            sql_on_peek: Mutex::new(Vec::new()),
            history_at_reply: Mutex::new(Vec::new()),
        })
    }
}
#[async_trait::async_trait]
impl CapabilityClient for Probe {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.inner.list_tools(endpoint, token).await
    }
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: Value,
        delegation: Option<&str>,
        call: &CallContext,
    ) -> anyhow::Result<CallResult> {
        self.inner
            .call_tool(endpoint, token, tool, arguments, delegation, call)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: Value,
        delegation: Option<&str>,
        user_credentials: Option<&UserCredentialToken>,
        call: &CallContext,
    ) -> anyhow::Result<CallOutcome> {
        let pool = self
            .pool
            .get()
            .expect("Probe.pool set after the world exists");
        if tool == "peek" {
            let sqls: Vec<String> = std::mem::take(&mut *self.sql_on_peek.lock().unwrap());
            for s in sqls {
                sqlx::query(&s).execute(pool).await.expect("probe sql");
            }
        }
        if tool == REPLY {
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT m.role, m.content::text FROM message m ORDER BY m.id")
                    .fetch_all(pool)
                    .await
                    .unwrap();
            self.history_at_reply.lock().unwrap().push(rows);
        }
        self.inner
            .call_tool_with_meta(
                endpoint,
                token,
                tool,
                arguments,
                delegation,
                user_credentials,
                call,
            )
            .await
    }
}

pub struct GuardSpec {
    pub name: &'static str,
    pub hooks: &'static [&'static str],
    pub hook_config: Value,
    pub granted: bool,
}
pub fn guard(name: &'static str, cfg: Value) -> GuardSpec {
    GuardSpec {
        name,
        hooks: &[REPLY],
        hook_config: json!({ REPLY: cfg }),
        granted: true,
    }
}

pub struct W {
    pub pool: PgPool,
    pub _g: kubeclaw_test_support::Guard,
    pub alice: PrincipalId,
    pub sink: Arc<EventSink>,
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
        is_error: false, structured_content: None,
    }
}
pub fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}
pub fn peek_tool() -> McpTool {
    McpTool {
        name: "peek".into(),
        description: "d".into(),
        input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None,
    }
}
pub fn mail_cap() -> FakeCapability {
    FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([("peek".to_string(), ok(text("peeked")))]),
    )
}
pub fn say_text(t: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(t.into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}
/// `[text, tool call]` in one model response (text BEFORE the call).
pub fn text_then_call(t: &str, id: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(t.into()),
        StreamEvent::ToolCall {
            id: id.into(),
            name: "mail__peek".into(),
            arguments: json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}
pub fn end_only() -> Vec<StreamEvent> {
    vec![StreamEvent::End {
        stop_reason: "end_turn".into(),
    }]
}

/// alice on `chan-1` with capability `mail` plus the given guards (seeded, `hook_config` set, granted per spec). `client` is the
/// capability client the turn uses (the fake itself, or a `Probe` around it); `tweak` edits the `TurnDeps` before it is shared.
pub async fn world_full(
    llm: FakeLlm,
    guards: &[GuardSpec],
    cap: Arc<FakeCapability>,
    client: Option<Arc<dyn CapabilityClient>>,
    presence: bool,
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
    let sink = Arc::new(EventSink::new(presence));
    let llm = Arc::new(llm);
    let client: Arc<dyn CapabilityClient> = client.unwrap_or_else(|| cap.clone());
    let mut d = rich_deps(pool.clone(), llm.clone(), client, sink.clone());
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
    world_full(
        FakeLlm::scripted(script),
        guards,
        Arc::new(cap),
        None,
        false,
        |_| {},
    )
    .await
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

#[allow(clippy::type_complexity)]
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

/// The arguments every call to `endpoint` received, in call order.
pub fn args_to(w: &W, endpoint: &str) -> Vec<Value> {
    w.cap
        .arguments()
        .into_iter()
        .filter(|(e, _)| e == endpoint)
        .map(|(_, a)| a)
        .collect()
}

async fn plan_for(w: &W, conv: &str) -> (TurnContext, ReplyPlan) {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    let plan = reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default())
        .await
        .unwrap()
        .expect("a plan");
    (ctx, plan)
}

fn deny_cap(name: &str, msg: Option<&str>) -> FakeCapability {
    let mut meta = json!({"kubeclaw/verdict": "deny"});
    if let Some(m) = msg {
        meta["kubeclaw/user_message"] = json!(m);
    }
    FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        &ep(name),
        REPLY,
        ok(json!([])),
        Some(meta),
    )
}

#[tokio::test]
async fn only_an_authorized_declaring_capability_is_in_scope_and_the_decision_is_audited_once() {
    let guards = [
        guard("ga", json!({})),
        GuardSpec {
            granted: false,
            ..guard("gb", json!({}))
        },
        GuardSpec {
            name: "gc",
            hooks: &[PRE],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let w = world(vec![], &guards, mail_cap()).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let authz = GuardAuthz::default();
    let plan = reply_hooks_in_scope(&w.deps, &ctx, &authz)
        .await
        .unwrap()
        .expect("ga is in scope");
    assert_eq!(
        plan.capabilities(),
        vec!["ga"],
        "gb is ungranted, gc declares another hook, mail declares none"
    );
    // a second look with the same memo does not decide (or audit) again
    reply_hooks_in_scope(&w.deps, &ctx, &authz)
        .await
        .unwrap()
        .unwrap();
    let denies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'capability:gb' AND verdict = 'deny'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        denies, 1,
        "one deny row for the ungranted guard however often the plan is asked"
    );
}

#[tokio::test]
async fn no_declaring_capability_or_no_keyring_means_no_plan() {
    let w = world(vec![], &[], mail_cap()).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    assert!(reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default())
        .await
        .unwrap()
        .is_none());
    let w = world_full(
        FakeLlm::scripted(vec![]),
        &[guard("ga", json!({}))],
        Arc::new(mail_cap()),
        None,
        false,
        |d| d.keyring = None,
    )
    .await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    assert!(
        reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default())
            .await
            .unwrap()
            .is_none(),
        "no keyring, no hooks"
    );
}

#[tokio::test]
async fn each_row_gets_its_own_payload_and_the_turn_id_and_text_only_for_include_text() {
    let guards = [
        guard("ga", json!({"include_text": true})),
        guard("gb", json!({})),
    ];
    let cap = mail_cap()
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
        .with_endpoint_answer(&ep("gb"), REPLY, ok(json!([])), None);
    let w = world(vec![], &guards, cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        Some("hello".into()),
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    assert_eq!(
        args_to(&w, &ep("ga")),
        vec![json!({"turn_kind": "inbound", "reply": "R", "text": "hello"})]
    );
    assert_eq!(
        args_to(&w, &ep("gb")),
        vec![json!({"turn_kind": "inbound", "reply": "R"})]
    );
    let ctxs = w.cap.contexts();
    assert!(ctxs
        .iter()
        .all(|(t, c)| t == REPLY && c.turn_id.as_deref() == Some(ctx.turn_id.0.as_str())));
    // a task-result turn has no text: include_text sends none
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::TaskResult, "R2"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    assert_eq!(
        args_to(&w, &ep("ga"))[1],
        json!({"turn_kind": "task_result", "reply": "R2"})
    );
    assert!(guard_audit(&w).await.is_empty(), "pass writes nothing");
}

#[tokio::test]
async fn deny_replace_and_failure_through_the_phase_audit_and_deliver_the_exact_text() {
    // deny with a message
    let w = world(
        vec![],
        &[guard("ga", json!({}))],
        deny_cap("ga", Some("not today")),
    )
    .await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Withheld("ga: not today".into()));
    let a = guard_audit(&w).await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        (
            a[0].0.as_str(),
            a[0].1.as_str(),
            a[0].2.as_str(),
            a[0].3.as_str()
        ),
        ("guard:ga", "invoke", "deny", "reply_denied")
    );
    assert_eq!(
        (a[0].4.as_deref(), a[0].5.as_deref()),
        (Some(ctx.turn_id.0.as_str()), Some("channel:chan-1"))
    );
    // deny without a message
    let w = world(vec![], &[guard("ga", json!({}))], deny_cap("ga", None)).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Withheld("ga: reply declined".into()));
    // one valid replace -> allow row
    let cap = FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        &ep("ga"),
        REPLY,
        ok(text("[redacted]")),
        Some(json!({"kubeclaw/verdict": "replace"})),
    );
    let w = world(vec![], &[guard("ga", json!({}))], cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Replaced("[redacted]".into()));
    let a = guard_audit(&w).await;
    assert_eq!(
        (a[0].2.as_str(), a[0].3.as_str()),
        ("allow", "reply_replaced")
    );
    // isError with no verdict: a closed Failure by default, a pass under on_error open
    let failing = || {
        FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
            &ep("ga"),
            REPLY,
            CallResult {
                content: json!([]),
                is_error: true, structured_content: None,
            },
            None,
        )
    };
    let w = world(vec![], &[guard("ga", json!({}))], failing()).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        v,
        ReplyVerdict::Withheld("reply withheld: guard ga unavailable".into())
    );
    assert_eq!(guard_audit(&w).await[0].3, "reply_guard_failed");
    let w = world(
        vec![],
        &[guard("ga", json!({"on_error": "open"}))],
        failing(),
    )
    .await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        v,
        ReplyVerdict::Pass,
        "an open reply guard that malfunctions delivers the original"
    );
    assert!(guard_audit(&w).await.is_empty());
}

#[tokio::test]
async fn a_guard_that_outlasts_its_budget_follows_on_error() {
    let slow = || {
        mail_cap()
            .with_delay(&ep("ga"), std::time::Duration::from_secs(5))
            .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
    };
    let w = world(vec![], &[guard("ga", json!({"budget_secs": 1}))], slow()).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        v,
        ReplyVerdict::Withheld("reply withheld: guard ga unavailable".into())
    );
    let w = world(
        vec![],
        &[guard("ga", json!({"budget_secs": 1, "on_error": "open"}))],
        slow(),
    )
    .await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
}

#[tokio::test]
async fn an_oversize_reply_payload_is_a_failure_closed_withholds_open_passes_and_the_hook_is_never_called(
) {
    let big = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
    for (cfg, want, audited) in [
        (
            json!({}),
            ReplyVerdict::Withheld("reply withheld: guard ga unavailable".into()),
            true,
        ),
        (json!({"on_error": "open"}), ReplyVerdict::Pass, false),
    ] {
        let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
        let w = world(vec![], &[guard("ga", cfg)], cap).await;
        let (ctx, plan) = plan_for(&w, "c1").await;
        let v = run_turn_reply_hooks(
            &w.deps,
            &ctx,
            &plan,
            turn_reply_args(TurnKind::Inbound, &big),
            None,
        )
        .await
        .unwrap();
        assert_eq!(v, want);
        assert!(
            args_to(&w, &ep("ga")).is_empty(),
            "the oversize payload never leaves the coordinator"
        );
        assert_eq!(guard_audit(&w).await.len(), usize::from(audited));
    }
}

#[tokio::test]
async fn the_plan_is_a_snapshot_a_later_manifest_change_or_revocation_changes_nothing() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(vec![], &[guard("ga", json!({}))], cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    // the hook is removed AND the principal's grants are revoked after the plan was taken
    sqlx::query("UPDATE capability_manifest SET hooks = '{}' WHERE name = 'ga'")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(w.alice.0.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    let v = run_turn_reply_hooks(
        &w.deps,
        &ctx,
        &plan,
        turn_reply_args(TurnKind::Inbound, "R"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    assert_eq!(
        args_to(&w, &ep("ga")).len(),
        1,
        "the snapshotted row was still called"
    );
    // a fresh plan sees the change
    assert!(reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default())
        .await
        .unwrap()
        .is_none());
}

// ---------- covered turns ----------

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}
fn ga_reply_post() -> [GuardSpec; 1] {
    [GuardSpec {
        name: "ga",
        hooks: &[REPLY, POST],
        hook_config: json!({REPLY: {}, POST: {"include_text": true}}),
        granted: true,
    }]
}
fn all_rows_text(r: &[(String, String)]) -> String {
    r.iter()
        .map(|(_, c)| c.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
fn assistant_rows(r: &[(String, String)]) -> Vec<String> {
    r.iter()
        .filter(|(role, _)| role == "assistant")
        .map(|(_, c)| c.clone())
        .collect()
}
async fn wait_until(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hang guard: the awaited state never arrived");
}

#[tokio::test]
async fn a_covered_pass_sends_no_chunk_delivers_the_full_text_restores_the_rows_and_post_sees_the_reply(
) {
    let cap = mail_cap()
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
        .with_endpoint_answer(&ep("ga"), POST, ok(json!([])), None);
    let w = world(
        vec![text_then_call("let me look. ", "c1"), say_text("all clear")],
        &ga_reply_post(),
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(
        w.sink.chunks().is_empty(),
        "a covered turn emits no OutboundChunk at all"
    );
    let (text, error, code, _) = w.sink.last_end();
    assert_eq!(
        (text.as_str(), error, code),
        ("let me look. all clear", None, None)
    );
    let a = assistant_rows(&rows(&w, "c1").await);
    assert_eq!(a.len(), 2);
    assert!(
        a[0].contains("let me look. ") && a[0].contains("tool_use"),
        "the text block is back after Pass: {}",
        a[0]
    );
    assert!(a[1].contains("all clear"));
    let to_ga = args_to(&w, &ep("ga"));
    assert_eq!(to_ga[0]["reply"], "let me look. all clear");
    assert_eq!(
        to_ga[1]["reply"], "let me look. all clear",
        "on_turn_post.reply equals the delivered text"
    );
    assert_eq!(to_ga[1]["outcome"], "completed");
    assert!(guard_audit(&w).await.is_empty());
}

#[tokio::test]
async fn a_turn_with_no_reply_guard_streams_exactly_as_before() {
    let w = world(
        vec![text_then_call("let me look. ", "c1"), say_text("all clear")],
        &[],
        mail_cap(),
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        w.sink.chunks(),
        vec!["let me look. ".to_string(), "all clear".to_string()]
    );
    let a = assistant_rows(&rows(&w, "c1").await);
    assert!(a[0].contains("let me look. ") && a[1].contains("all clear"));
}

#[tokio::test]
async fn text_before_a_tool_call_and_none_after_is_the_whole_reply_and_pass_restores_it() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(
        vec![text_then_call("only before the tool. ", "c1"), end_only()],
        &[guard("ga", json!({}))],
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        args_to(&w, &ep("ga"))[0]["reply"],
        "only before the tool. ",
        "the reply is the whole turn's text"
    );
    assert_eq!(w.sink.last_end().0, "only before the tool. ");
    let a = assistant_rows(&rows(&w, "c1").await);
    assert!(a[0].contains("only before the tool. "));
    assert_eq!(
        a[1], "[]",
        "the final row of a text-free iteration is the empty block list, as today"
    );
    // and a Replace on the same shape leaves NO early text behind
    let cap = mail_cap().with_endpoint_answer(
        &ep("ga"),
        REPLY,
        ok(text("[safe]")),
        Some(json!({"kubeclaw/verdict": "replace"})),
    );
    let w = world(
        vec![text_then_call("only before the tool. ", "c1"), end_only()],
        &[guard("ga", json!({}))],
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.last_end().0, "[safe]");
    let r = rows(&w, "c1").await;
    assert!(
        !all_rows_text(&r).contains("only before the tool."),
        "{r:?}"
    );
    let a = assistant_rows(&r);
    assert!(a[0].contains("tool_use") && !a[0].contains("\"text\""));
    assert!(a[1].contains("[safe]"));
}

#[tokio::test]
async fn an_empty_reply_is_sent_to_the_hook_and_a_replace_gives_the_turn_text() {
    let pass = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(vec![end_only()], &[guard("ga", json!({}))], pass).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(args_to(&w, &ep("ga"))[0]["reply"], "");
    assert_eq!(w.sink.last_end().0, "");
    assert_eq!(
        assistant_rows(&rows(&w, "c1").await),
        vec!["[]".to_string()]
    );
    let rep = mail_cap().with_endpoint_answer(
        &ep("ga"),
        REPLY,
        ok(text("fallback")),
        Some(json!({"kubeclaw/verdict": "replace"})),
    );
    let w = world(vec![end_only()], &[guard("ga", json!({}))], rep).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.last_end().0, "fallback");
    assert!(assistant_rows(&rows(&w, "c1").await)[0].contains("fallback"));
}

/// One covered turn: a rich-output tool, text before and after it, the given guards, then a second plain turn.
async fn covered_case(
    guards: &[GuardSpec],
    edit: impl FnOnce(FakeCapability) -> FakeCapability,
) -> W {
    let content = json!([{"type": "text", "text": "see attached"},
        {"type": "image", "data": b64(PNG), "mimeType": "image/png", "annotations": {"audience": ["user"]}}]);
    let cap = edit(FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([("peek".to_string(), ok(content))]),
    ));
    let w = world(
        vec![
            text_then_call("ORIGINAL-EARLY ", "c1"),
            say_text("ORIGINAL-LATE"),
            done(),
        ],
        guards,
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    w
}

/// History, the wire and the next prompt hold the delivered text and nothing of the original.
async fn assert_delivered(w: &W, delivered: &str) {
    let (text, error, code, rich) = w.sink.last_end();
    assert_eq!(
        (text.as_str(), error, code),
        (delivered, None, None),
        "a normal completed turn, not a wire error"
    );
    assert!(
        rich.attachments.is_empty() && rich.consulted_links.is_empty(),
        "rich output is dropped: the hook judged text only"
    );
    assert!(w.sink.chunks().is_empty());
    let r = rows(w, "c1").await;
    assert!(
        !all_rows_text(&r).contains("ORIGINAL"),
        "no model text survives: {r:?}"
    );
    let a = assistant_rows(&r);
    assert!(
        a[0].contains("tool_use"),
        "the earlier row keeps its tool_use"
    );
    let last: Value = serde_json::from_str(a.last().unwrap()).unwrap();
    assert_eq!(
        last,
        json!([{"type": "text", "text": delivered}]),
        "the final row holds exactly what the user saw"
    );
    let blobs: i64 = sqlx::query_scalar("SELECT count(*) FROM blob")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(blobs, 0, "staged attachments were never stored");
    say(w, "c1", "t-2", "next").await.unwrap();
    let prompt = format!("{:?}", w.llm.requests().last().unwrap().messages);
    assert!(
        prompt.contains(delivered),
        "the next turn's model sees what the user saw"
    );
    assert!(!prompt.contains("ORIGINAL"), "and never the original");
}

#[tokio::test]
async fn deny_with_a_message_delivers_cap_colon_message_and_rewrites_history() {
    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            ok(json!([])),
            Some(json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": "not today"})),
        )
    })
    .await;
    assert_delivered(&w, "ga: not today").await;
    let a = guard_audit(&w).await;
    assert_eq!(
        (a[0].0.as_str(), a[0].2.as_str(), a[0].3.as_str()),
        ("guard:ga", "deny", "reply_denied")
    );
    assert_eq!(
        (a[0].4.as_deref(), a[0].5.as_deref()),
        (Some("t-1"), Some("channel:chan-1"))
    );
}

#[tokio::test]
async fn deny_without_a_message_closed_failure_ambiguity_and_a_valid_replace_deliver_their_exact_texts(
) {
    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            ok(json!([])),
            Some(json!({"kubeclaw/verdict": "deny"})),
        )
    })
    .await;
    assert_delivered(&w, "ga: reply declined").await;

    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            CallResult {
                content: json!([]),
                is_error: true, structured_content: None,
            },
            None,
        )
    })
    .await;
    assert_delivered(&w, "reply withheld: guard ga unavailable").await;
    assert_eq!(guard_audit(&w).await[0].3, "reply_guard_failed");

    let rep = |t: &'static str| Some(json!({"kubeclaw/verdict": "replace", "t": t}));
    let w = covered_case(&[guard("ga", json!({})), guard("gb", json!({}))], |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(text("A")), rep("a"))
            .with_endpoint_answer(&ep("gb"), REPLY, ok(text("B")), rep("b"))
    })
    .await;
    assert_delivered(&w, "reply withheld by ga").await;
    // assert_delivered ran a second turn (t-2) that is ambiguous again: judge the first turn's rows
    let reasons: Vec<String> = guard_audit(&w)
        .await
        .into_iter()
        .filter(|r| r.4.as_deref() == Some("t-1"))
        .map(|r| r.3)
        .collect();
    assert_eq!(reasons, vec!["reply_ambiguous", "reply_ambiguous"]);

    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            ok(text("[safe]")),
            Some(json!({"kubeclaw/verdict": "replace"})),
        )
    })
    .await;
    assert_delivered(&w, "[safe]").await;
    let a = guard_audit(&w).await;
    assert_eq!(
        (a[0].2.as_str(), a[0].3.as_str()),
        ("allow", "reply_replaced")
    );

    // positive control: a plain pass keeps the staged attachment
    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
    })
    .await;
    assert_eq!(w.sink.last_end().3.attachments.len(), 1);
    assert_eq!(w.sink.last_end().0, "ORIGINAL-EARLY ORIGINAL-LATE");
}

#[tokio::test]
async fn an_open_failure_delivers_the_original_and_a_not_in_scope_principal_streams_as_before() {
    let w = covered_case(&[guard("ga", json!({"on_error": "open"}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            CallResult {
                content: json!([]),
                is_error: true, structured_content: None,
            },
            None,
        )
    })
    .await;
    let (text, ..) = w.sink.last_end();
    assert_eq!(text, "ORIGINAL-EARLY ORIGINAL-LATE");
    assert!(
        w.sink.chunks().is_empty(),
        "still covered: nothing streamed"
    );
    assert!(guard_audit(&w).await.is_empty());
    // not in scope (ungranted): uncovered, chunks stream, the guard is never called
    let ungranted = GuardSpec {
        granted: false,
        ..guard("ga", json!({}))
    };
    let w = covered_case(&[ungranted], |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
    })
    .await;
    assert_eq!(
        w.sink.chunks(),
        vec!["ORIGINAL-EARLY ".to_string(), "ORIGINAL-LATE".to_string()]
    );
    assert!(args_to(&w, &ep("ga")).is_empty());
}

#[tokio::test]
async fn a_deny_message_is_sanitised_in_the_end_and_history_and_absent_from_audit_and_logs() {
    let log = common::shared_log_buf();
    let hostile = "SECRET-NOTE \u{1b}[31m\u{202e}rtl\u{0}";
    let w = covered_case(&[guard("ga", json!({}))], |c| {
        c.with_endpoint_answer(
            &ep("ga"),
            REPLY,
            ok(json!([])),
            Some(json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": hostile})),
        )
    })
    .await;
    let expected = "ga: SECRET-NOTE [31mrtl";
    let (text, ..) = w.sink.last_end();
    assert_eq!(
        text, expected,
        "control and bidi characters never reach the user"
    );
    let r = rows(&w, "c1").await;
    assert!(
        all_rows_text(&r).contains("SECRET-NOTE [31mrtl"),
        "the persisted final row is the sanitised text"
    );
    assert!(!all_rows_text(&r).contains('\u{202e}') && !all_rows_text(&r).contains("\\u001b"));
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource ILIKE '%SECRET%' OR reason ILIKE '%SECRET%' OR via ILIKE '%SECRET%' OR turn_id ILIKE '%SECRET%'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logs.contains("turn finished"),
        "positive control: this binary's log lines are captured"
    );
    assert!(
        !logs.contains("SECRET-NOTE"),
        "the message is capability-authored text: debug only, never info"
    );
}

#[tokio::test]
async fn the_hook_sees_no_unvetted_text_in_history_while_it_decides() {
    let cap = Arc::new(mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None));
    let probe = Probe::new(cap.clone());
    let w = world_full(
        FakeLlm::scripted(vec![
            text_then_call("EARLY-HELD ", "c1"),
            say_text("LATE-HELD"),
        ]),
        &[guard("ga", json!({}))],
        cap,
        Some(probe.clone() as Arc<dyn CapabilityClient>),
        false,
        |_| {},
    )
    .await;
    probe.pool.set(w.pool.clone()).unwrap();
    say(&w, "c1", "t-1", "go").await.unwrap();
    let seen = probe.history_at_reply.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let during: String = seen[0]
        .iter()
        .map(|(_, c)| c.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        during.contains("tool_use"),
        "positive control: the hook can read history"
    );
    assert!(
        !during.contains("EARLY-HELD") && !during.contains("LATE-HELD"),
        "{during}"
    );
    let after = all_rows_text(&rows(&w, "c1").await);
    assert!(
        after.contains("EARLY-HELD") && after.contains("LATE-HELD"),
        "Pass restores both once decided"
    );
}

#[tokio::test]
async fn a_reply_guard_registered_mid_turn_does_not_cover_a_turn_that_started_uncovered() {
    let cap = Arc::new(mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None));
    let probe = Probe::new(cap.clone());
    let none = GuardSpec {
        name: "ga",
        hooks: &[],
        hook_config: json!({}),
        granted: true,
    };
    let w = world_full(
        FakeLlm::scripted(vec![
            text_then_call("EARLY ", "c1"),
            say_text("LATE"),
            say_text("next"),
        ]),
        &[none],
        cap,
        Some(probe.clone() as Arc<dyn CapabilityClient>),
        false,
        |_| {},
    )
    .await;
    probe.pool.set(w.pool.clone()).unwrap();
    probe.sql_on_peek.lock().unwrap().push(
        "UPDATE capability_manifest SET hooks = ARRAY['kubeclaw.on_turn_reply'] WHERE name = 'ga'"
            .into(),
    );
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        w.sink.chunks(),
        vec!["EARLY ".to_string(), "LATE".to_string()],
        "uncovered: it streamed"
    );
    assert!(
        all_rows_text(&rows(&w, "c1").await).contains("EARLY"),
        "and persisted as today"
    );
    assert!(
        args_to(&w, &ep("ga")).is_empty(),
        "the new hook was not called for this turn"
    );
    // the NEXT turn sees the change
    say(&w, "c1", "t-2", "again").await.unwrap();
    assert_eq!(args_to(&w, &ep("ga")).len(), 1);
    assert_eq!(
        w.sink.chunks().len(),
        2,
        "no new chunks: the second turn is covered"
    );
}

#[tokio::test]
async fn a_hook_removed_mid_turn_is_still_called_for_a_covered_turn_and_the_next_turn_streams() {
    let cap = Arc::new(mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None));
    let probe = Probe::new(cap.clone());
    let w = world_full(
        FakeLlm::scripted(vec![
            text_then_call("EARLY ", "c1"),
            say_text("LATE"),
            say_text("next"),
        ]),
        &[guard("ga", json!({}))],
        cap,
        Some(probe.clone() as Arc<dyn CapabilityClient>),
        false,
        |_| {},
    )
    .await;
    probe.pool.set(w.pool.clone()).unwrap();
    probe
        .sql_on_peek
        .lock()
        .unwrap()
        .push("UPDATE capability_manifest SET hooks = '{}' WHERE name = 'ga'".into());
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(w.sink.chunks().is_empty(), "covered at the start");
    assert_eq!(
        args_to(&w, &ep("ga")).len(),
        1,
        "the removed hook is still called for this turn"
    );
    say(&w, "c1", "t-2", "again").await.unwrap();
    assert_eq!(args_to(&w, &ep("ga")).len(), 1, "the next turn has no hook");
    assert_eq!(w.sink.chunks(), vec!["next".to_string()]);
}

#[tokio::test]
async fn a_principal_revoked_mid_turn_still_has_its_reply_sent_to_the_snapshotted_hook() {
    let cap = Arc::new(mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None));
    let probe = Probe::new(cap.clone());
    let w = world_full(
        FakeLlm::scripted(vec![
            text_then_call("EARLY ", "c1"),
            say_text("LATE"),
            say_text("next"),
        ]),
        &[guard("ga", json!({}))],
        cap,
        Some(probe.clone() as Arc<dyn CapabilityClient>),
        false,
        |_| {},
    )
    .await;
    probe.pool.set(w.pool.clone()).unwrap();
    probe.sql_on_peek.lock().unwrap().push(format!(
        "DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = '{}'",
        w.alice.0
    ));
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        args_to(&w, &ep("ga")).len(),
        1,
        "documented: the snapshotted hook still gets the reply of a turn the principal started"
    );
    assert_eq!(w.sink.last_end().0, "EARLY LATE");
    // the next turn: the principal holds nothing, so there is no plan and nothing is called
    say(&w, "c1", "t-2", "again").await.unwrap();
    assert_eq!(args_to(&w, &ep("ga")).len(), 1);
}

#[tokio::test]
async fn a_cancel_during_the_reply_phase_sends_no_chunk_persists_no_model_text_and_post_sees_cancelled(
) {
    let guards = [
        guard("ga", json!({"budget_secs": 30})),
        GuardSpec {
            name: "gp",
            hooks: &[POST],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let cap = mail_cap()
        .with_delay(&ep("ga"), Duration::from_secs(30))
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
        .with_endpoint_answer(&ep("gp"), POST, ok(json!([])), None);
    let w = world(
        vec![text_then_call("EARLY ", "c1"), say_text("LATE")],
        &guards,
        cap,
    )
    .await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let turn_id = ctx.turn_id.0.clone();
    let owner = Owner::new(w.alice, "");
    let key = SlotKey::new(CHAN, "c1");
    let slot = match w.deps.turn_control.enter(
        key.clone(),
        Admission {
            turn_id,
            owner: owner.clone(),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let d = w.deps.clone();
    let run = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&d, ctx, Some("go".into()), Vec::new()).await
    });
    wait_until(|| !args_to(&w, &ep("ga")).is_empty()).await; // the hook is sleeping inside its call
    w.deps
        .turn_control
        .cancel_for_owner(&key, &owner, Canceller::Principal(w.alice));
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();
    assert!(w.sink.chunks().is_empty());
    let (_, error, code, _) = w.sink.last_end();
    assert_eq!(code.as_deref(), Some(TURN_CANCELLED_CODE));
    assert!(error.is_some());
    let r = rows(&w, "c1").await;
    assert!(
        !all_rows_text(&r).contains("EARLY") && !all_rows_text(&r).contains("LATE"),
        "no unvetted text persisted: {r:?}"
    );
    assert_eq!(args_to(&w, &ep("gp"))[0]["outcome"], "cancelled");
}

#[tokio::test]
async fn a_deadline_during_the_reply_phase_and_a_stream_error_after_a_tool_round_leave_no_text_and_post_sees_failed(
) {
    // deadline: the hook sleeps past a 3 s turn deadline
    let guards = [
        guard("ga", json!({"budget_secs": 30})),
        GuardSpec {
            name: "gp",
            hooks: &[POST],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let cap = mail_cap()
        .with_delay(&ep("ga"), Duration::from_secs(30))
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
        .with_endpoint_answer(&ep("gp"), POST, ok(json!([])), None);
    let w = world_full(
        FakeLlm::scripted(vec![text_then_call("EARLY ", "c1"), say_text("LATE")]),
        &guards,
        Arc::new(cap),
        None,
        false,
        |d| d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(3))),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(60), say(&w, "c1", "t-1", "go"))
        .await
        .expect("the deadline must fire on its own")
        .unwrap();
    assert!(w.sink.chunks().is_empty());
    assert_eq!(w.sink.last_end().2.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert!(!all_rows_text(&rows(&w, "c1").await).contains("EARLY"));
    assert_eq!(args_to(&w, &ep("gp"))[0]["outcome"], "failed");

    // stream error in the second model call
    let cap = mail_cap()
        .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None)
        .with_endpoint_answer(&ep("gp"), POST, ok(json!([])), None);
    let w = world_full(
        FakeLlm::scripted_ending_in_error(vec![text_then_call("EARLY ", "c1"), say_text("LATE")]),
        &guards,
        Arc::new(cap),
        None,
        false,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(w.sink.chunks().is_empty());
    let (text, error, ..) = w.sink.last_end();
    assert_eq!(
        (text.as_str(), error.as_deref()),
        ("", Some(TURN_ERROR_MESSAGE))
    );
    let r = rows(&w, "c1").await;
    assert!(
        !all_rows_text(&r).contains("EARLY") && !all_rows_text(&r).contains("LATE"),
        "{r:?}"
    );
    assert_eq!(args_to(&w, &ep("gp"))[0]["outcome"], "failed");
}

#[tokio::test]
async fn scheduled_and_task_result_turns_are_covered_too() {
    let guards = [GuardSpec {
        name: "ga",
        hooks: &[REPLY],
        hook_config: json!({REPLY: {"include_text": true}}),
        granted: true,
    }];
    for (kind, user, want_kind) in [
        (
            TurnKind::Scheduled,
            Some("payload text".to_string()),
            "scheduled",
        ),
        (TurnKind::TaskResult, None, "task_result"),
    ] {
        let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
        let w = world(vec![say_text("the reply")], &guards, cap).await;
        let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
        ctx.kind = kind;
        run_turn(&w.deps, ctx, user.clone(), Vec::new())
            .await
            .unwrap();
        assert!(w.sink.chunks().is_empty(), "{want_kind} is covered");
        let args = &args_to(&w, &ep("ga"))[0];
        assert_eq!(args["turn_kind"], want_kind);
        assert_eq!(args["reply"], "the reply");
        match user {
            Some(t) => assert_eq!(args["text"], t.as_str(), "the schedule payload is the text"),
            None => assert!(args.get("text").is_none(), "a task-result turn has no text"),
        }
    }
}

#[tokio::test]
async fn presence_brackets_a_covered_turn_with_zero_chunks() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(
        FakeLlm::scripted(vec![say_text("hello")]),
        &[guard("ga", json!({}))],
        Arc::new(cap),
        None,
        true,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let ev = w.sink.events();
    let pos = |f: &dyn Fn(&Ev) -> bool| ev.iter().position(f).expect("event present");
    let typing_on = pos(&|e| *e == Ev::Presence(true));
    let typing_off = pos(&|e| *e == Ev::Presence(false));
    let end = pos(&|e| matches!(e, Ev::End { .. }));
    assert!(
        typing_on < typing_off && typing_off < end,
        "typing=true, then typing=false, then the End: {ev:?}"
    );
    assert!(!ev.iter().any(|e| matches!(e, Ev::Chunk(_))));
}

#[tokio::test]
async fn mid_turn_compaction_never_summarises_held_text_and_the_next_prompt_still_has_it() {
    let usage = |n: u32| StreamEvent::usage(n, None);
    let script = vec![
        vec![
            StreamEvent::TextDelta("HELD-TEXT ".into()),
            usage(1_000),
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "mail__peek".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        vec![
            usage(60_000),
            StreamEvent::ToolCall {
                id: "c2".into(),
                name: "mail__peek".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        say_text("SUMMARY-OF-THE-EARLIER-PART"),
        say_text("final answer"),
    ];
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(
        FakeLlm::scripted(script),
        &[guard("ga", json!({}))],
        Arc::new(cap),
        None,
        false,
        |d| d.context_window_tokens = 64_000,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let reqs: Vec<CompletionRequest> = w.llm.requests();
    let summary_req = reqs
        .iter()
        .find(|r| r.system.as_deref() == Some(SUMMARIZE_SYSTEM_PROMPT))
        .expect("compaction fired");
    assert!(
        !format!("{:?}", summary_req.messages).contains("HELD-TEXT"),
        "unvetted text never enters a summarisation request"
    );
    let last = reqs.last().unwrap();
    assert!(
        format!("{:?}", last.messages).contains("HELD-TEXT"),
        "the model's own context in the turn is unaffected by the reload"
    );
    assert_eq!(w.sink.last_end().0, "HELD-TEXT final answer");
    assert!(
        all_rows_text(&rows(&w, "c1").await).contains("HELD-TEXT"),
        "Pass restored it in the database"
    );
}

#[tokio::test]
async fn a_covered_scheduled_turn_with_tool_iterations_emits_zero_chunks() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(
        vec![text_then_call("EARLY ", "c1"), say_text("LATE")],
        &[guard("ga", json!({}))],
        cap,
    )
    .await;
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.kind = TurnKind::Scheduled;
    run_turn(&w.deps, ctx, Some("payload".into()), Vec::new())
        .await
        .unwrap();
    assert!(
        w.sink.chunks().is_empty(),
        "a covered scheduled turn streams nothing"
    );
    assert_eq!(w.sink.last_end().0, "EARLY LATE");
    assert_eq!(args_to(&w, &ep("ga"))[0]["turn_kind"], "scheduled");
}

#[tokio::test]
async fn mid_turn_compaction_summarises_a_prefix_that_contains_a_held_row_without_its_text() {
    let usage = |n: u32| StreamEvent::usage(n, None);
    let call = |id: &str| StreamEvent::ToolCall {
        id: id.into(),
        name: "mail__peek".into(),
        arguments: json!({}),
    };
    let tool_end = || StreamEvent::End {
        stop_reason: "tool_use".into(),
    };
    let script = vec![
        vec![
            StreamEvent::TextDelta("HELD-A ".into()),
            usage(1_000),
            call("c1"),
            tool_end(),
        ],
        vec![
            StreamEvent::TextDelta("HELD-B ".into()),
            usage(60_000),
            call("c2"),
            tool_end(),
        ],
        say_text("SUMMARY-OF-THE-EARLIER-PART"),
        say_text("final answer"),
    ];
    // Two big tool results: the earliest cut whose tail fits (a quarter of the window) comes AFTER the first held row.
    let big = FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([("peek".to_string(), ok(text(&"z".repeat(40_000))))]),
    )
    .with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(
        FakeLlm::scripted(script),
        &[guard("ga", json!({}))],
        Arc::new(big),
        None,
        false,
        |d| d.context_window_tokens = 64_000,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let reqs: Vec<CompletionRequest> = w.llm.requests();
    let summary_req = reqs
        .iter()
        .find(|r| r.system.as_deref() == Some(SUMMARIZE_SYSTEM_PROMPT))
        .expect("compaction fired");
    let sent = format!("{:?}", summary_req.messages);
    assert!(sent.contains("\"c1\""), "positive control: the held row's tool_use (the first iteration) is in the summarised prefix");
    assert!(
        !sent.contains("HELD-A"),
        "the held row's text never enters the summarisation request: {sent}"
    );
    assert!(!sent.contains("HELD-B"), "{sent}");
    assert_eq!(w.sink.last_end().0, "HELD-A HELD-B final answer");
    let after = all_rows_text(&rows(&w, "c1").await);
    assert!(
        after.contains("HELD-A") && after.contains("HELD-B"),
        "Pass restores a row even if it was folded into a summary"
    );
}

// ---------- on_turn_post metadata ----------

const RES: &str = "kubeclaw.on_tool_result";

fn meta_spec(name: &'static str, include_metadata: bool) -> GuardSpec {
    GuardSpec {
        name,
        hooks: &[POST],
        hook_config: json!({POST: {"include_metadata": include_metadata}}),
        granted: true,
    }
}
fn post_args(w: &W, name: &str) -> Value {
    args_to(w, &ep(name))
        .last()
        .cloned()
        .expect("an on_turn_post call")
}
fn calls(list: &[(&str, &str)]) -> Vec<StreamEvent> {
    let mut v: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name)| StreamEvent::ToolCall {
            id: (*id).into(),
            name: (*name).into(),
            arguments: json!({}),
        })
        .collect();
    v.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    v
}
fn usage(input: u32, output: Option<u32>) -> StreamEvent {
    StreamEvent::usage(input, output)
}
/// `[(name, source, outcome)]` of a report's tools, asserting every duration is an integer.
fn tool_triples(report: &Value) -> Vec<(String, String, String)> {
    report["tools"]
        .as_array()
        .expect("tools is always present for an opted-in row")
        .iter()
        .map(|t| {
            assert!(t["duration_ms"].is_u64(), "{t}");
            (
                t["name"].as_str().unwrap().into(),
                t["source"].as_str().unwrap().into(),
                t["outcome"].as_str().unwrap().into(),
            )
        })
        .collect()
}
fn t3(n: &str, s: &str, o: &str) -> (String, String, String) {
    (n.into(), s.into(), o.into())
}
fn full_cap() -> FakeCapability {
    let tools = ["peek", "fail", "send", "read"].map(|n| McpTool {
        name: n.into(),
        description: "d".into(),
        input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None,
    });
    FakeCapability::new(
        tools.to_vec(),
        HashMap::from([
            ("peek".to_string(), ok(text("peeked"))),
            (
                "fail".to_string(),
                CallResult {
                    content: text("it failed"),
                    is_error: true, structured_content: None,
                },
            ),
            ("send".to_string(), ok(text("sent"))),
            ("read".to_string(), ok(text("read"))),
        ]),
    )
}
fn post_ok(c: FakeCapability, names: &[&str]) -> FakeCapability {
    names.iter().fold(c, |c, n| {
        c.with_endpoint_answer(&ep(n), POST, ok(json!([])), None)
    })
}

#[tokio::test]
async fn an_opted_in_row_gets_every_tool_outcome_and_an_unopted_row_gets_the_two_base_keys() {
    let guards = [
        meta_spec("gm", true),
        meta_spec("gq", false),
        GuardSpec {
            name: "vault",
            hooks: &[],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let cap = Arc::new(post_ok(full_cap(), &["gm", "gq"]));
    let probe = Probe::new(cap.clone());
    let script = vec![
        {
            let mut v = vec![usage(100, None), usage(100, Some(7))];
            v.extend(calls(&[
                ("k1", "mail__peek"),
                ("k2", "mail__fail"),
                ("k3", "nope__nothing"),
                ("k4", "vault__read"),
                ("k5", "mail__send"),
            ]));
            v
        },
        vec![
            usage(200, None),
            StreamEvent::TextDelta("done".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ];
    let w = world_full(
        FakeLlm::scripted(script),
        &guards,
        cap,
        Some(probe.clone() as Arc<dyn CapabilityClient>),
        false,
        |_| {},
    )
    .await;
    probe.pool.set(w.pool.clone()).unwrap();
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    // the first tool call revokes vault AFTER the tool list was built: step 9 re-authorization then refuses vault__read
    probe
        .sql_on_peek
        .lock()
        .unwrap()
        .push("DELETE FROM role_permission WHERE resource = 'capability:vault'".into());
    say(&w, "c1", "t-1", "go").await.unwrap();

    let report = post_args(&w, "gm");
    assert_eq!(
        tool_triples(&report),
        vec![
            t3("mail__peek", "capability", "ok"),
            t3("mail__fail", "capability", "error"),
            t3(UNKNOWN, "unknown", "refused"),
            t3("vault__read", "capability", "denied"),
            t3("mail__send", "capability", "denied"), // an approval refusal (PromptFailed: this sink cannot deliver a prompt)
        ]
    );
    assert_eq!(
        report["usage"],
        json!({"input_tokens": 300, "output_tokens": 7, "model_calls": 2}),
        "call 2 reported no output tokens"
    );
    assert_eq!(
        (report["turn_kind"].as_str(), report["outcome"].as_str()),
        (Some("inbound"), Some("completed"))
    );
    let wire = report.to_string();
    for secret in [
        "nope__nothing",
        "peeked",
        "it failed",
        "sent",
        "\"text\"",
        "\"reply\"",
    ] {
        assert!(
            !wire.contains(secret),
            "metadata is content-free; found {secret} in {wire}"
        );
    }
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPostArgs, &report).unwrap();
    assert_eq!(
        post_args(&w, "gq"),
        json!({"turn_kind": "inbound", "outcome": "completed"}),
        "no opt-in: the two base keys only"
    );
}
const UNKNOWN: &str = "kubeclaw/unknown_tool";

#[tokio::test]
async fn withheld_beats_error_and_a_replaced_error_stays_an_error() {
    // a deny guard on tool results: every dispatched result is withheld, an isError one too
    let guards = [
        meta_spec("gm", true),
        GuardSpec {
            name: "gt",
            hooks: &[RES],
            hook_config: json!({}),
            granted: true,
        },
    ];
    let cap = post_ok(full_cap(), &["gm"]).with_endpoint_answer(
        &ep("gt"),
        RES,
        ok(json!([])),
        Some(json!({"kubeclaw/verdict": "deny"})),
    );
    let w = world(
        vec![
            calls(&[("k1", "mail__fail"), ("k2", "mail__peek")]),
            say_text("done"),
        ],
        &guards,
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        tool_triples(&post_args(&w, "gm")),
        vec![
            t3("mail__fail", "capability", "withheld"),
            t3("mail__peek", "capability", "withheld")
        ]
    );
    // a replace guard: the ORIGINAL result's isError decides
    let cap = post_ok(full_cap(), &["gm"]).with_endpoint_answer(
        &ep("gt"),
        RES,
        ok(text("[x]")),
        Some(json!({"kubeclaw/verdict": "replace"})),
    );
    let w = world(
        vec![
            calls(&[("k1", "mail__fail"), ("k2", "mail__peek")]),
            say_text("done"),
        ],
        &guards,
        cap,
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        tool_triples(&post_args(&w, "gm")),
        vec![
            t3("mail__fail", "capability", "error"),
            t3("mail__peek", "capability", "ok")
        ],
        "Replaced-from-error is error, Replaced-from-success is ok"
    );
}

#[tokio::test]
async fn a_registry_tool_reports_the_registry_source() {
    let cap = post_ok(full_cap(), &["gm"]);
    let canned = HashMap::from([(
        "reg_tool".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "r"}], "isError": false})),
    )]);
    let w = world_full(
        FakeLlm::scripted(vec![calls(&[("k1", "reg_tool")]), say_text("done")]),
        &[meta_spec("gm", true)],
        Arc::new(cap),
        None,
        false,
        |d| d.jobs = Arc::new(FakeJobRunner::new(canned)),
    )
    .await;
    common::insert_tool(&w.pool, "reg_tool").await;
    grant_both(&w.pool, &w.alice, CHAN, "tool:reg_tool").await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(
        tool_triples(&post_args(&w, "gm")),
        vec![t3("reg_tool", "registry", "ok")]
    );
}

#[tokio::test]
async fn more_than_sixty_four_calls_keep_the_first_sixty_four_and_flag_the_truncation() {
    let seventy: Vec<(String, &str)> = (0..70).map(|i| (format!("k{i}"), "mail__peek")).collect();
    let refs: Vec<(&str, &str)> = seventy.iter().map(|(a, b)| (a.as_str(), *b)).collect();
    let w = world(
        vec![calls(&refs), say_text("done")],
        &[meta_spec("gm", true)],
        post_ok(full_cap(), &["gm"]),
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let report = post_args(&w, "gm");
    assert_eq!(report["tools"].as_array().unwrap().len(), 64);
    assert_eq!(report["tools_truncated"], json!(true));
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPostArgs, &report).unwrap();
}

#[tokio::test]
async fn a_turn_refused_before_the_model_reports_no_tools_and_zero_model_calls() {
    let guards = [
        GuardSpec {
            name: "gd",
            hooks: &[PRE],
            hook_config: json!({}),
            granted: true,
        },
        meta_spec("gm", true),
    ];
    let cap = post_ok(full_cap(), &["gm"]).with_endpoint_answer(
        &ep("gd"),
        PRE,
        ok(json!([])),
        Some(json!({"kubeclaw/verdict": "deny"})),
    );
    let w = world(vec![], &guards, cap).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert!(w.llm.requests().is_empty(), "the model never ran");
    assert_eq!(
        post_args(&w, "gm"),
        json!({"turn_kind": "inbound", "outcome": "refused", "tools": [], "usage": {"model_calls": 0}})
    );
}

#[tokio::test]
async fn a_model_error_after_the_first_call_still_counts_that_calls_usage() {
    let cap = post_ok(full_cap(), &["gm"]);
    let w = world_full(
        FakeLlm::scripted_ending_in_error(vec![vec![
            usage(500, None),
            StreamEvent::TextDelta("partial".into()),
        ]]),
        &[meta_spec("gm", true)],
        Arc::new(cap),
        None,
        false,
        |_| {},
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let report = post_args(&w, "gm");
    assert_eq!(report["outcome"], "failed");
    assert_eq!(
        report["usage"],
        json!({"input_tokens": 500, "model_calls": 1}),
        "drop-safe: the call's usage seen so far is counted; no output count was reported"
    );
    assert_eq!(report["tools"], json!([]));
}

#[tokio::test]
async fn no_usage_events_at_all_report_only_model_calls() {
    let w = world(
        vec![say_text("hi")],
        &[meta_spec("gm", true)],
        post_ok(full_cap(), &["gm"]),
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(post_args(&w, "gm")["usage"], json!({"model_calls": 1}));
}

// ---------- mandatory scope on the reply guard (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.5) ----------

fn all_guard(name: &'static str) -> GuardSpec {
    GuardSpec { granted: false, ..guard(name, json!({"scope": "all"})) }
}

async fn authz_rows(w: &W, resource: &str, verdict: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = $2")
        .bind(resource)
        .bind(verdict)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_all_reply_guard_is_in_the_plan_for_an_ungranted_principal_and_writes_no_authz_row() {
    let ungranted_default = GuardSpec { granted: false, ..guard("gb", json!({})) };
    let w = world(vec![], &[all_guard("ga"), ungranted_default], mail_cap()).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let plan = reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default()).await.unwrap().expect("ga is in scope");
    assert_eq!(plan.capabilities(), vec!["ga"], "gb (granted scope, no grant) is not");
    assert_eq!(authz_rows(&w, "capability:ga", "deny").await + authz_rows(&w, "capability:ga", "allow").await, 0, "no authorization for an all row");
    assert_eq!(authz_rows(&w, "capability:gb", "deny").await, 1, "positive control: the granted-scope row was authorized (and denied)");
}

#[tokio::test]
async fn an_all_reply_guard_covers_inbound_scheduled_and_task_result_turns_and_holds_the_reply() {
    let script = vec![say_text("hello"), say_text("hello"), say_text("hello")];
    let w = world(script, &[all_guard("ga")], deny_cap("ga", Some("not today"))).await;
    // a task-result turn has no text (as in `scheduled_and_task_result_turns_are_covered_too`): pass `None` for it
    for (i, (kind, text)) in [(TurnKind::Inbound, Some("go")), (TurnKind::Scheduled, Some("go")), (TurnKind::TaskResult, None)].into_iter().enumerate() {
        let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, &format!("c{i}")).await;
        ctx.kind = kind;
        ctx.native_identity = Some("alice-native".to_string());
        run_turn(&w.deps, ctx, text.map(|t| t.to_string()), Vec::new()).await.unwrap();
        assert_eq!(w.sink.last_end().0, "ga: not today", "{kind:?}: the reply was held and denied for an ungranted principal");
    }
    assert!(w.sink.chunks().is_empty(), "a covered turn never streams: not one OutboundChunk on any kind");
    assert_eq!(args_to(&w, &ep("ga")).len(), 3);
    let kinds: Vec<String> = args_to(&w, &ep("ga")).iter().map(|a| a["turn_kind"].as_str().unwrap().to_string()).collect();
    assert_eq!(kinds, vec!["inbound", "scheduled", "task_result"]);
}

#[tokio::test]
async fn the_reply_plan_is_snapshotted_so_a_mid_turn_scope_change_changes_nothing() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(vec![], &[all_guard("ga")], cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    // the scope is removed after the plan was taken; alice still holds no grant
    sqlx::query(r#"UPDATE capability_manifest SET hook_config = '{}'::jsonb WHERE name = 'ga'"#).execute(&w.pool).await.unwrap();
    let v = run_turn_reply_hooks(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, "R"), None).await.unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    assert_eq!(args_to(&w, &ep("ga")).len(), 1, "the snapshotted all row was still called, and was not re-authorized");
    assert_eq!(authz_rows(&w, "capability:ga", "deny").await, 0, "the reply phase asked the policy engine nothing");
    // a fresh plan sees the change
    assert!(reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default()).await.unwrap().is_none());
}

#[tokio::test]
async fn an_all_reply_guard_with_no_keyring_means_no_plan_and_no_calls() {
    // spec D12: without a keyring no delegation or identity token can be minted, so `all` changes nothing: no hooks, no calls
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(FakeLlm::scripted(vec![]), &[all_guard("ga")], Arc::new(cap), None, false, |d| d.keyring = None).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    assert!(
        reply_hooks_in_scope(&w.deps, &ctx, &GuardAuthz::default()).await.unwrap().is_none(),
        "no keyring, no hooks, whatever the scope"
    );
    assert!(args_to(&w, &ep("ga")).is_empty(), "and the guard was never called");
}

#[tokio::test]
async fn an_all_reply_guard_with_uses_gets_a_service_delegation() {
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world(vec![], &[all_guard("ga")], cap).await;
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}'::jsonb WHERE name = 'ga'"#).execute(&w.pool).await.unwrap();
    let svc = common::seed_service_principal(&w.pool, "ga").await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    run_turn_reply_hooks(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, "R"), None).await.unwrap();
    let d = w.cap.calls_with_delegation().into_iter().find(|((e, _, t), _)| e == &ep("ga") && t == REPLY).and_then(|(_, d)| d).expect("a delegation");
    let c = w.deps.keyring.as_ref().unwrap().verify_delegation(&d).unwrap();
    assert_eq!((c.mode, c.sub.as_str()), (DelegationMode::Service, svc.0.to_string().as_str()));
}

// ------------------------------------------------------------------ rich output (docs/specs/2026-11-10-v2-reply-guard-rich.md)

/// One covered turn like `covered_case`, with a caller-supplied tool result and script.
async fn rich_case(
    guards: &[GuardSpec],
    content: Value,
    script: Vec<Vec<StreamEvent>>,
    edit: impl FnOnce(FakeCapability) -> FakeCapability,
) -> W {
    let cap = edit(FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([("peek".to_string(), ok(content))]),
    ));
    let w = world(script, guards, cap).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    w
}

fn image_and_link() -> Value {
    json!([{"type": "text", "text": "see attached"},
        {"type": "image", "data": b64(PNG), "mimeType": "image/png", "annotations": {"audience": ["user"]}},
        {"type": "resource_link", "uri": "https://example.com/a", "title": "A"}])
}
fn standard_script() -> Vec<Vec<StreamEvent>> {
    vec![text_then_call("ORIGINAL-EARLY ", "c1"), say_text("ORIGINAL-LATE"), done()]
}
/// A reply with no text of its own: the model only calls the tool, then says nothing.
fn rich_only_script() -> Vec<Vec<StreamEvent>> {
    let call_only = vec![
        StreamEvent::ToolCall { id: "c1".into(), name: "mail__peek".into(), arguments: json!({}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ];
    vec![call_only, end_only(), done()]
}
fn png_sha() -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(PNG))
}
fn rich_json() -> Value {
    json!({"attachments": [{"source": "tool", "mimeType": "image/png", "size": PNG.len(), "sha256": png_sha(), "data": b64(PNG)}],
           "links": [{"uri": "https://example.com/a", "title": "A"}]})
}
const BOTH: &str = "ORIGINAL-EARLY ORIGINAL-LATE";
fn pass(c: FakeCapability, name: &str) -> FakeCapability {
    c.with_endpoint_answer(&ep(name), REPLY, ok(json!([])), None)
}
async fn blob_count(w: &W) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM blob").fetch_one(&w.pool).await.unwrap()
}

#[tokio::test]
async fn an_include_rich_guard_receives_the_image_and_the_link_and_a_pass_delivers_both() {
    let w = rich_case(&[guard("ga", json!({"include_rich": true}))], image_and_link(), standard_script(), |c| pass(c, "ga")).await;
    let sent = args_to(&w, &ep("ga"));
    assert_eq!(sent, vec![json!({"turn_kind": "inbound", "reply": BOTH, "rich": rich_json()})]);
    let (shown, error, code, rich) = w.sink.last_end();
    assert_eq!((shown.as_str(), error, code), (BOTH, None, None));
    assert_eq!((rich.attachments.len(), rich.consulted_links.len()), (1, 1), "a pass keeps the rich output");
    assert_eq!(blob_count(&w).await, 1, "and stores the delivery");
    assert!(guard_audit(&w).await.is_empty(), "pass writes nothing");
}

#[tokio::test]
async fn deny_and_replace_drop_rich_output_for_an_include_rich_guard() {
    let cases = [
        (json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": "no"}), json!([]), "ga: no"),
        (json!({"kubeclaw/verdict": "replace"}), text("[safe]"), "[safe]"),
    ];
    for (meta, content, want) in cases {
        let w = rich_case(&[guard("ga", json!({"include_rich": true}))], image_and_link(), standard_script(), |c| {
            c.with_endpoint_answer(&ep("ga"), REPLY, ok(content.clone()), Some(meta.clone()))
        })
        .await;
        assert_eq!(args_to(&w, &ep("ga"))[0]["rich"], rich_json(), "control: the guard really received the view: {meta}");
        let (shown, _, _, rich) = w.sink.last_end();
        assert_eq!(shown, want);
        assert!(rich.attachments.is_empty() && rich.consulted_links.is_empty(), "{meta}");
        assert_eq!(blob_count(&w).await, 0, "staged attachments were never stored");
    }
}

#[tokio::test]
async fn a_guard_without_include_rich_gets_todays_payload_and_text_only_turns_get_no_rich() {
    let w = rich_case(
        &[guard("ga", json!({})), guard("gb", json!({"include_rich": false, "include_text": true}))],
        image_and_link(),
        standard_script(),
        |c| pass(pass(c, "ga"), "gb"),
    )
    .await;
    assert_eq!(args_to(&w, &ep("ga")), vec![json!({"turn_kind": "inbound", "reply": BOTH})], "no rich key at all");
    assert_eq!(args_to(&w, &ep("gb")), vec![json!({"turn_kind": "inbound", "reply": BOTH, "text": "go"})]);
    assert_eq!(w.sink.last_end().3.attachments.len(), 1, "their pass still delivers rich output unreviewed, by design");
    // an opted-in guard on a text-only turn gets exactly today's payload
    let w = world(
        vec![text_then_call("A ", "c1"), say_text("B"), done()],
        &[guard("gc", json!({"include_rich": true}))],
        pass(mail_cap(), "gc"),
    )
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(args_to(&w, &ep("gc")), vec![json!({"turn_kind": "inbound", "reply": "A B"})]);
    // a rich-only reply: `reply` is "" and rich carries the content
    let w = rich_case(&[guard("gd", json!({"include_rich": true}))], image_and_link(), rich_only_script(), |c| pass(c, "gd")).await;
    assert_eq!(args_to(&w, &ep("gd")), vec![json!({"turn_kind": "inbound", "reply": "", "rich": rich_json()})]);
}

#[tokio::test]
async fn two_rows_only_the_opted_in_one_receives_rich() {
    let w = rich_case(
        &[guard("ga", json!({"include_rich": true})), guard("gb", json!({}))],
        image_and_link(),
        standard_script(),
        |c| pass(pass(c, "ga"), "gb"),
    )
    .await;
    assert_eq!(args_to(&w, &ep("ga"))[0]["rich"], rich_json());
    assert!(args_to(&w, &ep("gb"))[0].get("rich").is_none());
    assert_eq!(args_to(&w, &ep("ga"))[0]["reply"], args_to(&w, &ep("gb"))[0]["reply"]);
}

#[tokio::test]
async fn every_built_rich_payload_validates_against_the_args_schema() {
    let w = rich_case(
        &[guard("ga", json!({"include_rich": true, "include_text": true})), guard("gb", json!({"include_rich": true}))],
        image_and_link(),
        standard_script(),
        |c| pass(pass(c, "ga"), "gb"),
    )
    .await;
    for name in ["ga", "gb"] {
        for payload in args_to(&w, &ep(name)) {
            kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnReplyArgs, &payload).unwrap_or_else(|e| panic!("{name}: {e:?}: {payload}"));
            assert!(payload["rich"].is_object(), "{name}");
        }
    }
}

#[tokio::test]
async fn drop_rich_delivers_the_text_without_rich_keeps_history_and_audits_allow() {
    let flag = Some(json!({"kubeclaw/drop_rich": true}));
    let w = rich_case(&[guard("ga", json!({"include_rich": true}))], image_and_link(), standard_script(), |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), flag.clone())
    })
    .await;
    let (shown, error, code, rich) = w.sink.last_end();
    assert_eq!((shown.as_str(), error, code), (BOTH, None, None), "the text is delivered unchanged");
    assert!(rich.attachments.is_empty() && rich.consulted_links.is_empty(), "no attachment and no link");
    assert!(w.sink.chunks().is_empty(), "still a covered turn");
    assert_eq!(blob_count(&w).await, 0, "a staged delivery is never stored");
    let r = rows(&w, "c1").await;
    let a = assistant_rows(&r);
    let last: Value = serde_json::from_str(a.last().unwrap()).unwrap();
    assert_eq!(last, json!([{"type": "text", "text": "ORIGINAL-LATE"}]), "persisted as a pass: the model's own final row");
    assert!(a[0].contains("ORIGINAL-EARLY"), "the held earlier row is restored with its text: {a:?}");
    let audit = guard_audit(&w).await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(
        (audit[0].0.as_str(), audit[0].1.as_str(), audit[0].2.as_str(), audit[0].3.as_str()),
        ("guard:ga", "invoke", "allow", "reply_rich_dropped")
    );
    assert_eq!((audit[0].4.as_deref(), audit[0].5.as_deref()), (Some("t-1"), Some("channel:chan-1")));
    // the next turn's prompt holds the model's text (history is unchanged by a drop)
    say(&w, "c1", "t-2", "next").await.unwrap();
    let prompt = format!("{:?}", w.llm.requests().last().unwrap().messages);
    assert!(prompt.contains("ORIGINAL-LATE"), "{prompt}");
}

#[tokio::test]
async fn drop_rich_from_a_row_that_did_not_opt_in_still_drops() {
    let flag = Some(json!({"kubeclaw/drop_rich": true}));
    let w = rich_case(&[guard("ga", json!({}))], image_and_link(), standard_script(), |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), flag.clone())
    })
    .await;
    assert!(args_to(&w, &ep("ga"))[0].get("rich").is_none(), "it never saw the view");
    let (shown, _, _, rich) = w.sink.last_end();
    assert_eq!(shown, BOTH);
    assert!(rich.attachments.is_empty() && rich.consulted_links.is_empty(), "the flag only narrows, so any row may set it");
    assert_eq!(guard_audit(&w).await[0].3, "reply_rich_dropped");
}

#[tokio::test]
async fn drop_rich_on_a_rich_only_reply_delivers_the_fixed_text() {
    let flag = Some(json!({"kubeclaw/drop_rich": true}));
    let w = rich_case(&[guard("ga", json!({"include_rich": true}))], image_and_link(), rich_only_script(), |c| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), flag.clone())
    })
    .await;
    let (shown, error, code, rich) = w.sink.last_end();
    assert_eq!((shown.as_str(), error, code), ("ga: attachments and links withheld", None, None));
    assert!(rich.attachments.is_empty() && rich.consulted_links.is_empty());
    let a = assistant_rows(&rows(&w, "c1").await);
    assert_eq!(a.last().unwrap(), "[]", "storage stays a pass: the model said nothing");
    assert_eq!(guard_audit(&w).await.len(), 1);
    // a turn with nothing to drop: the flag is ignored, nothing is audited
    let w = world(vec![text_then_call("A ", "c1"), say_text("B"), done()], &[guard("gb", json!({}))], mail_cap().with_endpoint_answer(&ep("gb"), REPLY, ok(json!([])), flag.clone())).await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    assert_eq!(w.sink.last_end().0, "A B");
    assert!(guard_audit(&w).await.is_empty(), "nothing was dropped, so nothing is audited");
}

#[tokio::test]
async fn on_turn_post_receives_the_delivered_text_after_a_drop_rich() {
    let flag = Some(json!({"kubeclaw/drop_rich": true}));
    let spec = || {
        [GuardSpec {
            name: "ga",
            hooks: &[REPLY, POST],
            hook_config: json!({REPLY: {"include_rich": true}, POST: {"include_text": true}}),
            granted: true,
        }]
    };
    let post_reply = |w: &W| {
        let sent = args_to(w, &ep("ga"));
        assert_eq!(sent.len(), 2, "one reply call and one post call: {sent:?}");
        sent[1]["reply"].clone()
    };
    let answer = |c: FakeCapability| {
        c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), flag.clone())
            .with_endpoint_answer(&ep("ga"), POST, ok(json!([])), None)
    };
    // a reply with text: the model text is what was delivered, and what the post hook sees
    let w = rich_case(&spec(), image_and_link(), standard_script(), answer).await;
    assert_eq!(w.sink.last_end().0, BOTH);
    assert_eq!(post_reply(&w), json!(BOTH), "on_turn_post.reply is the delivered model text");
    // a rich-only reply: the fixed text
    let w = rich_case(&spec(), image_and_link(), rich_only_script(), answer).await;
    assert_eq!(w.sink.last_end().0, "ga: attachments and links withheld");
    assert_eq!(post_reply(&w), json!("ga: attachments and links withheld"), "on_turn_post.reply is the fixed text");
}

#[tokio::test]
async fn drop_rich_ranks_below_replace_and_closed_failure_and_two_droppers_name_the_first() {
    let flag = || Some(json!({"kubeclaw/drop_rich": true}));
    let ga_flag = |c: FakeCapability| c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), flag());
    // replace outranks the drop; only the replace is audited
    let w = rich_case(&[guard("ga", json!({})), guard("gb", json!({}))], image_and_link(), standard_script(), |c| {
        ga_flag(c).with_endpoint_answer(&ep("gb"), REPLY, ok(text("[safe]")), Some(json!({"kubeclaw/verdict": "replace"})))
    })
    .await;
    assert_eq!(w.sink.last_end().0, "[safe]");
    assert_eq!(guard_audit(&w).await.iter().map(|r| r.3.as_str()).collect::<Vec<_>>(), vec!["reply_replaced"]);
    // a deny outranks it
    let w = rich_case(&[guard("ga", json!({})), guard("gb", json!({}))], image_and_link(), standard_script(), |c| {
        ga_flag(c).with_endpoint_answer(&ep("gb"), REPLY, ok(json!([])), Some(json!({"kubeclaw/verdict": "deny"})))
    })
    .await;
    assert_eq!(w.sink.last_end().0, "gb: reply declined");
    // a closed failure outranks it
    let w = rich_case(&[guard("ga", json!({})), guard("gb", json!({}))], image_and_link(), standard_script(), |c| {
        ga_flag(c).with_endpoint_answer(&ep("gb"), REPLY, CallResult { content: json!([]), is_error: true, structured_content: None }, None)
    })
    .await;
    assert_eq!(w.sink.last_end().0, "reply withheld: guard gb unavailable");
    // an open failure beside a dropper does not stop the drop
    let w = rich_case(&[guard("ga", json!({})), guard("gb", json!({"on_error": "open"}))], image_and_link(), standard_script(), |c| {
        ga_flag(c).with_endpoint_answer(&ep("gb"), REPLY, CallResult { content: json!([]), is_error: true, structured_content: None }, None)
    })
    .await;
    assert_eq!(w.sink.last_end().0, BOTH);
    assert!(w.sink.last_end().3.attachments.is_empty());
    // two droppers on a rich-only reply: the first in name order is named, and each writes a row
    let w = rich_case(&[guard("ga", json!({})), guard("gb", json!({}))], image_and_link(), rich_only_script(), |c| {
        ga_flag(c).with_endpoint_answer(&ep("gb"), REPLY, ok(json!([])), flag())
    })
    .await;
    assert_eq!(w.sink.last_end().0, "ga: attachments and links withheld");
    assert_eq!(
        guard_audit(&w).await.iter().map(|r| (r.0.as_str(), r.3.as_str())).collect::<Vec<_>>(),
        vec![("guard:ga", "reply_rich_dropped"), ("guard:gb", "reply_rich_dropped")]
    );
    // a flag that is not exactly true changes nothing: the pass delivers everything
    for bad in [json!("true"), json!(1), json!(false)] {
        let w = rich_case(&[guard("ga", json!({}))], image_and_link(), standard_script(), |c| {
            c.with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), Some(json!({"kubeclaw/drop_rich": bad.clone()})))
        })
        .await;
        assert_eq!(w.sink.last_end().3.attachments.len(), 1, "{bad}");
        assert!(guard_audit(&w).await.is_empty(), "{bad}");
    }
}

#[tokio::test]
async fn an_over_budget_reply_omits_every_item_and_the_row_payload_stays_under_the_ceiling() {
    let cap = pass(mail_cap(), "ga");
    let w = world(vec![], &[guard("ga", json!({"include_rich": true}))], cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let png = |n: usize| {
        let mut v = PNG.to_vec();
        v.resize(n, 7);
        v
    };
    let blocks: Vec<Value> = [100 * 1024, 1024, 100 * 1024 + 1]
        .iter()
        .map(|n| json!({"type": "image", "data": b64(&png(*n)), "mimeType": "image/png", "annotations": {"audience": ["user"]}}))
        .collect();
    let mut state = TurnRichState::default();
    normalize_tool_content("t1", &json!({"content": blocks, "isError": false}), &mut state, true);
    let review = RichReview::from_state(&state);
    let reply = "x".repeat(8_283_000);
    let v = run_turn_reply_hooks_rich(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, &reply), None, ReplyRich::Review(&review))
        .await
        .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    let sent = args_to(&w, &ep("ga"));
    assert_eq!(sent.len(), 1, "the row WAS called: its payload did not trip the inline ceiling");
    assert!(serde_json::to_vec(&sent[0]).unwrap().len() <= MAX_INLINE_CONTENT_BYTES);
    let items = sent[0]["rich"]["attachments"].as_array().unwrap();
    let omitted: Vec<bool> = items.iter().map(|i| i.get("data_omitted") == Some(&json!(true))).collect();
    assert_eq!(omitted, vec![true, false, true], "the walk continues past a large item to a small one that fits");
    assert!(items[1]["data"].is_string());
    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnReplyArgs, &sent[0]).unwrap();
}

#[tokio::test]
async fn unavailable_rich_fails_a_closed_row_and_skips_an_open_row() {
    let cap = pass(pass(pass(mail_cap(), "ga"), "gb"), "gc");
    let guards = [
        guard("ga", json!({"include_rich": true})),
        guard("gb", json!({"include_rich": true, "on_error": "open"})),
        guard("gc", json!({})),
    ];
    let w = world(vec![], &guards, cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks_rich(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, "R"), None, ReplyRich::Unavailable("x".into()))
        .await
        .unwrap();
    assert_eq!(v, ReplyVerdict::Withheld("reply withheld: guard ga unavailable".into()), "the closed opted-in row is a Failure");
    assert!(args_to(&w, &ep("ga")).is_empty() && args_to(&w, &ep("gb")).is_empty(), "opted-in rows are never called with a partial view");
    assert_eq!(args_to(&w, &ep("gc")), vec![json!({"turn_kind": "inbound", "reply": "R"})], "a row that did not opt in is called as before");
    assert_eq!(guard_audit(&w).await.iter().map(|r| (r.0.as_str(), r.3.as_str())).collect::<Vec<_>>(), vec![("guard:ga", "reply_guard_failed")]);
    // only the open row opted in: it contributes nothing and the original reply stands
    let cap = pass(pass(mail_cap(), "gb"), "gc");
    let w = world(vec![], &[guard("gb", json!({"include_rich": true, "on_error": "open"})), guard("gc", json!({}))], cap).await;
    let (ctx, plan) = plan_for(&w, "c1").await;
    let v = run_turn_reply_hooks_rich(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, "R"), None, ReplyRich::Unavailable("x".into()))
        .await
        .unwrap();
    assert_eq!(v, ReplyVerdict::Pass);
    assert!(args_to(&w, &ep("gb")).is_empty());
    assert!(guard_audit(&w).await.is_empty(), "an open failure writes no row");
    // `Unreviewed` and `NoRich` never skip a row and never add rich
    for rich in [ReplyRich::Unreviewed, ReplyRich::NoRich] {
        let w = world(vec![], &[guard("gb", json!({"include_rich": true}))], pass(mail_cap(), "gb")).await;
        let (ctx, plan) = plan_for(&w, "c1").await;
        run_turn_reply_hooks_rich(&w.deps, &ctx, &plan, turn_reply_args(TurnKind::Inbound, "R"), None, rich).await.unwrap();
        assert_eq!(args_to(&w, &ep("gb")), vec![json!({"turn_kind": "inbound", "reply": "R"})]);
    }
}

// ---------- thinking (docs/specs/2026-11-27-v2-thinking.md T5) ----------

/// A covered turn that thinks: the thinking is generated and stored (so the loop continues) but never delivered, never streamed and never
/// handed to a hook (`on_turn_reply`, `on_turn_post` metadata included).
#[tokio::test]
async fn a_covered_turn_stores_thinking_but_no_hook_or_delivery_ever_sees_it() {
    let think = |sig: &str| {
        StreamEvent::ThinkingBlock(
            json!({"type": "thinking", "thinking": format!("PRIVATE-THOUGHT-{sig}"), "signature": format!("SIG-{sig}")}),
        )
    };
    let script = vec![
        vec![
            StreamEvent::ThinkingDelta("PRIVATE-THOUGHT-1".into()),
            think("1"),
            StreamEvent::TextDelta("HELD-TEXT ".into()),
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "mail__peek".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        vec![
            think("2"),
            StreamEvent::TextDelta("final answer".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ];
    let both = GuardSpec {
        name: "ga",
        hooks: &[REPLY, POST],
        hook_config: json!({REPLY: {}, POST: {"include_metadata": true}}),
        granted: true,
    };
    let cap = post_ok(mail_cap(), &["ga"]).with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(FakeLlm::scripted(script), &[both], Arc::new(cap), None, false, |d| {
        d.thinking_budget = Some(2048)
    })
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();

    let reqs = w.llm.requests();
    assert_eq!(reqs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![Some(2048), Some(2048)]);
    assert!(
        format!("{:?}", reqs[1].messages).contains("SIG-1"),
        "the held row's thinking still reaches the model's own next call"
    );
    let (end_text, ..) = w.sink.last_end();
    assert_eq!(end_text, "HELD-TEXT final answer");
    assert!(w.sink.chunks().is_empty(), "a covered turn streams nothing");
    let hook_args = args_to(&w, &ep("ga")).iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    assert!(!hook_args.contains("PRIVATE-THOUGHT") && !hook_args.contains("SIG-"), "{hook_args}");
    assert!(hook_args.contains("HELD-TEXT"), "positive control: the reply hook did get the reply text");
    let stored = all_rows_text(&rows(&w, "c1").await);
    assert!(stored.contains("SIG-1") && stored.contains("SIG-2"), "the rows keep the thinking: {stored}");
}

/// A covered turn whose held rows are reloaded from the database (`restore_held` after a mid-turn compaction) still replays them with
/// their thinking, and keeps asking for thinking.
#[tokio::test]
async fn a_covered_turn_reloaded_after_compaction_still_replays_held_rows_with_thinking() {
    let think = |sig: &str| {
        StreamEvent::ThinkingBlock(json!({"type": "thinking", "thinking": format!("PRIVATE-{sig}"), "signature": format!("SIG-{sig}")}))
    };
    let usage = |n: u32| StreamEvent::usage(n, None);
    let call = |id: &str| StreamEvent::ToolCall { id: id.into(), name: "mail__peek".into(), arguments: json!({}) };
    let tool_end = || StreamEvent::End { stop_reason: "tool_use".into() };
    let script = vec![
        vec![think("1"), StreamEvent::TextDelta("HELD-TEXT ".into()), usage(1_000), call("c1"), tool_end()],
        vec![think("2"), usage(60_000), call("c2"), tool_end()],
        say_text("SUMMARY-OF-THE-EARLIER-PART"),
        vec![think("3"), StreamEvent::TextDelta("final answer".into()), StreamEvent::End { stop_reason: "end_turn".into() }],
    ];
    let cap = mail_cap().with_endpoint_answer(&ep("ga"), REPLY, ok(json!([])), None);
    let w = world_full(FakeLlm::scripted(script), &[guard("ga", json!({}))], Arc::new(cap), None, false, |d| {
        d.context_window_tokens = 64_000;
        d.thinking_budget = Some(2048);
    })
    .await;
    say(&w, "c1", "t-1", "go").await.unwrap();
    let reqs = w.llm.requests();
    let summary = reqs.iter().position(|r| r.system.as_deref() == Some(SUMMARIZE_SYSTEM_PROMPT)).expect("compaction fired");
    assert_eq!(reqs[summary].thinking_budget, None);
    let after = &reqs[summary + 1];
    assert_eq!(after.thinking_budget, Some(2048), "the reloaded loop still has every row's thinking");
    let seen = format!("{:?}", after.messages);
    assert!(seen.contains("HELD-TEXT") && seen.contains("SIG-1") && seen.contains("SIG-2"), "{seen}");
    assert_eq!(w.sink.last_end().0, "HELD-TEXT final answer");
}

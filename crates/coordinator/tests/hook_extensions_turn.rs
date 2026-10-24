//! Reply hooks (docs/specs/2026-10-23-v2-hook-extensions.md): the plan, the phase and covered turns through a real `run_turn`:
//! real Postgres, `FakeLlm`, `FakeCapability` answering per (endpoint, tool). Capabilities: `mail` (tool `peek`) and any number of
//! guards `ga`, `gb`, ... each at `http://<name>.test/mcp`, granted to alice on `chan-1` unless a spec says otherwise.
#![allow(dead_code)] // the harness is shared by the plan tests here and the turn-level tests below
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[allow(unused_imports)] // done/result_text/tool_call are used by the Task 6 turn-level tests
use common::{done, grant_both, insert_user, result_text, rich_deps, tool_call, turn_ctx};
use kubeclaw_coordinator::capability::{CallContext, CallOutcome, UserCredentialToken};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::hooks::{
    reply_hooks_in_scope, run_turn_reply_hooks, turn_reply_args, GuardAuthz, ReplyPlan,
    ReplyVerdict, MAX_INLINE_CONTENT_BYTES,
};
use kubeclaw_coordinator::turn::{
    run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps, TurnKind,
};
use kubeclaw_coordinator::{CallResult, CapabilityClient, FakeCapability, McpTool, RouteOutcome};
use kubeclaw_store::PrincipalId;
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
                is_error: true,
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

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

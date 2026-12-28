//! The hook-notice worker (docs/specs/2026-10-30-v2-hook-notices.md 4.6): real Postgres, the real `RegistryOutboundSink` over an
//! in-process `ConnectionRegistry` (frames are read off the adapter-side receiver), and a scripted sink for send outcomes.
mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use kubeclaw_coordinator::hook_notice::{run_hook_notice_pass, wire_text};
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink, RouteOutcome};
use kubeclaw_proto::channel::{coordinator_msg, CoordinatorMsg, Features, OutboundOrigin};
use kubeclaw_store::hook_notice::{enqueue, NewNotice};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

const CHAN: &str = "chan-n";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    owner: Uuid,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    policy: Arc<kubeclaw_policy::SqlPolicyEngine>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let owner = common::insert_user(&pool, "alice").await.0;
    kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "room").await.unwrap();
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let policy = Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone()));
    W { pool, _g: g, owner, registry, sink, policy }
}

fn attach(w: &W, instance: &str) -> mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>> {
    let (tx, rx) = mpsc::channel(64);
    // tool_events declared, so an undeclared adapter's stripping cannot make the empty-tool_failures assertion vacuous
    let features = Features { tool_events: true, ..Default::default() };
    w.registry.attach(instance.to_string(), features, tx, "h".to_string());
    rx
}

#[derive(Debug, PartialEq)]
enum Frame {
    Start { turn_id: String, conversation_ref: String, origin: i32 },
    End { turn_id: String, text: String, error: bool, failures: usize, attachments: usize },
}

fn frames(rx: &mut mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>) -> Vec<Frame> {
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        match m.unwrap().payload {
            Some(coordinator_msg::Payload::OutboundStart(s)) => {
                out.push(Frame::Start { turn_id: s.turn_id, conversation_ref: s.conversation_ref, origin: s.origin })
            }
            Some(coordinator_msg::Payload::OutboundEnd(e)) => out.push(Frame::End {
                turn_id: e.turn_id,
                text: e.text,
                error: e.error.is_some(),
                failures: e.tool_failures.len(),
                attachments: e.attachments.len(),
            }),
            _ => {}
        }
    }
    out
}

fn notice(w: &W, instance: &str, conv: &str, cap: &str, key: &str) -> NewNotice {
    NewNotice {
        principal: w.owner,
        capability: cap.into(),
        hook: "kubeclaw/on_tool_result".into(),
        channel_instance: instance.into(),
        conversation_ref: conv.into(),
        turn_ref: None,
        text: "scan found 3 issues".into(),
        dedupe_key: key.into(),
    }
}

async fn queue(w: &W, n: NewNotice) {
    enqueue(&w.pool, &[n]).await.unwrap();
}

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_notice").fetch_one(pool).await.unwrap()
}
async fn sent(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_notice WHERE sent_at IS NOT NULL").fetch_one(pool).await.unwrap()
}

#[test]
fn the_wire_text_is_the_capability_a_colon_and_the_text() {
    assert_eq!(wire_text("echo", "hi there"), "echo: hi there");
    let cap = "a-capability-name";
    let text = "x".repeat(500);
    assert_eq!(wire_text(cap, &text).chars().count(), 500 + cap.len() + 2, "at most 500 + the name + 2");
}

#[tokio::test]
async fn a_notice_is_sent_once_as_an_unsolicited_start_and_end_and_the_row_stays_marked_sent() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue(&w, notice(&w, CHAN, "room", "echo", "k-1")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1);
    let got = frames(&mut rx);
    assert_eq!(got.len(), 2, "{got:?}");
    let (Frame::Start { turn_id: s, conversation_ref, origin }, Frame::End { turn_id: e, text, error, failures, attachments }) =
        (&got[0], &got[1])
    else {
        panic!("a Start then an End: {got:?}")
    };
    assert_eq!(s, e, "one self-contained turn");
    assert!(Uuid::parse_str(s).is_ok(), "a fresh turn id");
    assert_eq!((conversation_ref.as_str(), *origin), ("room", OutboundOrigin::OriginUnsolicited as i32));
    assert_eq!(text, "echo: scan found 3 issues");
    assert_eq!((*error, *failures, *attachments), (false, 0, 0), "no error code, no tool failures, no rich content");
    assert_eq!((rows(&w.pool).await, sent(&w.pool).await), (1, 1), "the row stays for the rate limit, marked sent");
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 0, "never sent twice");
    assert!(frames(&mut rx).is_empty());
}

#[tokio::test]
async fn an_offline_adapter_defers_the_notice_and_it_is_sent_exactly_once_on_reconnect() {
    let w = world().await;
    queue(&w, notice(&w, CHAN, "room", "echo", "k-1")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 0, "no live session: nothing is sent");
    assert_eq!((rows(&w.pool).await, sent(&w.pool).await), (1, 0), "still queued");
    let mut rx = attach(&w, CHAN);
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1);
    let ends: Vec<_> = frames(&mut rx).into_iter().filter(|f| matches!(f, Frame::End { .. })).collect();
    assert_eq!(ends.len(), 1, "exactly one notice");
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 0);
}

#[tokio::test]
async fn a_restarted_worker_resends_an_unsent_row() {
    let w = world().await;
    queue(&w, notice(&w, CHAN, "room", "echo", "k-1")).await;
    // "restart": a brand-new registry/sink (nothing in memory) over the same database
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(registry.clone());
    let (tx, mut rx) = mpsc::channel(8);
    registry.attach(CHAN.to_string(), Features { tool_events: true, ..Default::default() }, tx, "h".to_string());
    assert_eq!(run_hook_notice_pass(&w.pool, &sink, w.policy.as_ref()).await.unwrap(), 1);
    assert_eq!(frames(&mut rx).len(), 2);
}

#[tokio::test]
async fn stale_rows_are_pruned_unsent_and_sent_rows_are_pruned_at_24_hours() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue(&w, notice(&w, CHAN, "room", "echo", "stale")).await;
    sqlx::query("UPDATE hook_notice SET created_at = now() - interval '25 hours'").execute(&w.pool).await.unwrap();
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 0);
    assert!(frames(&mut rx).is_empty(), "a stale notice is never sent");
    assert_eq!(rows(&w.pool).await, 0, "pruned unsent");
    // a sent row survives the rate-limit window and goes at 24 h
    queue(&w, notice(&w, CHAN, "room", "echo", "fresh")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1);
    assert_eq!((rows(&w.pool).await, sent(&w.pool).await), (1, 1));
    sqlx::query("UPDATE hook_notice SET created_at = now() - interval '25 hours'").execute(&w.pool).await.unwrap();
    run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap();
    assert_eq!(rows(&w.pool).await, 0, "a sent row is pruned at 24 h");
}

#[tokio::test]
async fn a_notice_for_an_erased_conversation_is_dropped_and_the_channel_learns_nothing() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue(&w, notice(&w, CHAN, "never-created", "echo", "gone-conv")).await;
    queue(&w, notice(&w, CHAN, "room", "echo", "control")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1, "only the control is sent");
    let ends: Vec<_> = frames(&mut rx).into_iter().filter(|f| matches!(f, Frame::End { .. })).collect();
    assert_eq!(ends.len(), 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT dedupe_key FROM hook_notice").fetch_all(&w.pool).await.unwrap();
    assert_eq!(left, ["control"], "the row for the missing conversation was deleted");
}

#[tokio::test]
async fn a_missing_channel_instance_and_a_disabled_principal_drop_the_row_too() {
    let w = world().await;
    let _ghost = attach(&w, "ghost-chan"); // live session, but no channel_instance row
    let mut rx = attach(&w, CHAN);
    queue(&w, notice(&w, "ghost-chan", "room", "echo", "ghost")).await;
    queue(&w, notice(&w, CHAN, "room", "echo", "control")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1);
    assert_eq!(rows(&w.pool).await, 1, "the ghost-channel row is gone");
    frames(&mut rx);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.owner).execute(&w.pool).await.unwrap();
    queue(&w, notice(&w, CHAN, "room", "other", "disabled")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 0);
    assert!(frames(&mut rx).is_empty(), "a disabled principal is told nothing");
    let left: Vec<String> = sqlx::query_scalar("SELECT dedupe_key FROM hook_notice WHERE sent_at IS NULL").fetch_all(&w.pool).await.unwrap();
    assert!(left.is_empty(), "the disabled principal's pending row was dropped: {left:?}");
}

#[tokio::test]
async fn an_offline_instances_backlog_cannot_starve_a_live_one() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    for i in 0..60 {
        // distinct capabilities keep each under the hourly limit
        queue(&w, notice(&w, "offline-chan", "room", &format!("cap-{i}"), &format!("off-{i}"))).await;
    }
    queue(&w, notice(&w, CHAN, "room", "echo", "live")).await;
    assert_eq!(run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()).await.unwrap(), 1, "the live instance is served in the first pass");
    assert_eq!(frames(&mut rx).len(), 2);
    assert_eq!(sent(&w.pool).await, 1);
}

/// A sink whose `send_end` answers from a script, recording what it was asked to send.
struct Scripted {
    answers: Mutex<VecDeque<anyhow::Result<RouteOutcome>>>,
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl OutboundSink for Scripted {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, turn_id: &str, text: &str, _error: Option<String>, _rich: OutboundRich) -> anyhow::Result<RouteOutcome> {
        self.sent.lock().unwrap().push((turn_id.to_string(), text.to_string()));
        self.answers.lock().unwrap().pop_front().expect("a scripted answer")
    }
}

#[tokio::test]
async fn only_delivered_buffered_and_deduped_mark_the_row_sent_other_outcomes_retry() {
    for (label, answer, expect_sent) in [
        ("delivered", Ok(RouteOutcome::Delivered), true),
        ("buffered", Ok(RouteOutcome::Buffered), true),
        ("deduped", Ok(RouteOutcome::Deduped), true),
        ("unknown instance", Ok(RouteOutcome::UnknownInstance), false),
        ("dropped", Ok(RouteOutcome::Dropped), false),
        ("send error", Err(anyhow::anyhow!("boom")), false),
    ] {
        let w = world().await;
        queue(&w, notice(&w, CHAN, "room", "echo", "k-1")).await;
        let sink = Scripted { answers: Mutex::new(VecDeque::from([answer, Ok(RouteOutcome::Delivered)])), sent: Mutex::new(vec![]) };
        run_hook_notice_pass(&w.pool, &sink, w.policy.as_ref()).await.unwrap();
        assert_eq!(sent(&w.pool).await, i64::from(expect_sent), "{label}");
        if !expect_sent {
            // the next pass retries the same row and now succeeds
            assert_eq!(run_hook_notice_pass(&w.pool, &sink, w.policy.as_ref()).await.unwrap(), 1, "{label}: retried");
            assert_eq!(sent(&w.pool).await, 1, "{label}");
            assert_eq!(sink.sent.lock().unwrap().len(), 2, "{label}: asked twice");
        }
    }
}

#[tokio::test]
async fn two_concurrent_passes_send_a_row_once() {
    let w = world().await;
    let mut rx = attach(&w, CHAN);
    queue(&w, notice(&w, CHAN, "room", "echo", "k-1")).await;
    let (a, b) = tokio::join!(
        run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref()),
        run_hook_notice_pass(&w.pool, w.sink.as_ref(), w.policy.as_ref())
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1, "exactly one replica sends it");
    let ends: Vec<_> = frames(&mut rx).into_iter().filter(|f| matches!(f, Frame::End { .. })).collect();
    assert_eq!(ends.len(), 1);
}

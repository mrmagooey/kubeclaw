//! The approval frames of active mode (HA R9 Task 5, plan decisions 6, 7, 8 and 9): the structured request, the text prompt (the ephemeral
//! Start and End pair), the resolution and the redact are rows of the one ordered outbox. The gate treats the prompt as delivered only when a
//! must-deliver enqueue was stored, so a prompt nobody can receive is withdrawn by id. Every race is forced (explicit drains, a long poll),
//! never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::approvals_world::{self as aw, OutboundHook};
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::channel::outbound_route::ActiveOutbound;
use kubeclaw_coordinator::channel::registry::RouteOutcome;
use kubeclaw_coordinator::channel::sink::RegistryOutboundSink;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_proto::channel::{Approval, ApprovalRequest, ApprovalResolved, Features};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::FrameKind;
use outbound_world::{replica, until, world, Replica, HASH, REF};
use sqlx::PgPool;
use uuid::Uuid;

/// Long enough that no poll wakes a watch inside a test.
const LONG: Duration = Duration::from_secs(600);

fn streaming() -> Features {
    Features {
        streaming: true,
        ..Features::default()
    }
}

fn approvals() -> Features {
    Features {
        streaming: true,
        approvals: true,
        ..Features::default()
    }
}

fn request(conversation_ref: &str) -> ApprovalRequest {
    ApprovalRequest {
        approval: Some(Approval {
            id: Uuid::new_v4().to_string(),
            conversation_ref: conversation_ref.into(),
            ..Default::default()
        }),
        arguments_json: "{}".into(),
        prompt_text: "prompt".into(),
    }
}

fn resolved() -> ApprovalResolved {
    ApprovalResolved {
        approval_id: Uuid::new_v4().to_string(),
        state: "approved".into(),
        resolution: "channel".into(),
        conversation_ref: REF.into(),
    }
}

/// `(turn_id, kind, state, claimed_by)` of the instance's rows in id order.
async fn rows(pool: &PgPool, instance: &str) -> Vec<(String, String, String, Option<Uuid>)> {
    sqlx::query_as("SELECT turn_id, kind, state, claimed_by FROM channel_outbound WHERE channel_instance_id = $1 ORDER BY id")
        .bind(instance)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn kinds(pool: &PgPool, instance: &str) -> Vec<String> {
    rows(pool, instance)
        .await
        .into_iter()
        .map(|r| r.1)
        .collect()
}

#[tokio::test]
async fn approvals_enabled_for_follows_the_feature_of_the_current_session_on_any_replica() {
    let w = world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    a.sink.bind_turn("t", "c1");
    assert!(
        !a.sink.approvals_enabled_for("t").await,
        "no session anywhere"
    );
    let _declares = b.attach("c1", approvals()).await;
    assert!(
        a.sink.approvals_enabled_for("t").await,
        "B declares approvals"
    );
    let _plain = b.attach("c1", streaming()).await;
    assert!(
        !a.sink.approvals_enabled_for("t").await,
        "the newer session of B declares none"
    );
    assert!(
        !a.sink.approvals_enabled_for("unbound").await,
        "an unbound turn fails closed"
    );
}

#[tokio::test]
async fn a_session_without_approvals_gets_the_text_prompt_as_start_then_end_rows_in_order() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut s = r.attach("c1", streaming()).await;
    r.sink.bind_turn("t", "c1");
    assert!(!r.sink.approvals_enabled_for("t").await);
    assert_eq!(
        r.sink
            .send_ephemeral_reply("t", "f1", REF, "approve?")
            .await,
        RouteOutcome::Delivered
    );
    assert_eq!(s.received(), vec!["start:f1", "end:f1"]);
    let state = rows(&w.pool, "c1").await;
    assert_eq!(
        state
            .iter()
            .map(|x| (x.0.as_str(), x.1.as_str(), x.2.as_str()))
            .collect::<Vec<_>>(),
        vec![("f1", "start", "sent"), ("f1", "end", "sent")]
    );
    let redeliver: Vec<bool> =
        sqlx::query_scalar("SELECT redeliver FROM channel_outbound ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        redeliver,
        vec![false, false],
        "an ephemeral prompt is never resent"
    );
}

#[tokio::test]
async fn an_existing_prompt_row_is_deduped_and_not_delivered_twice() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut s = r.attach("c1", streaming()).await;
    r.sink.bind_turn("t", "c1");
    let first = r
        .sink
        .send_ephemeral_reply("t", "f1", REF, "approve?")
        .await;
    let second = r
        .sink
        .send_ephemeral_reply("t", "f1", REF, "approve?")
        .await;
    assert_eq!(
        (first, second),
        (RouteOutcome::Delivered, RouteOutcome::Deduped)
    );
    assert_eq!(s.received(), vec!["start:f1", "end:f1"]);
    assert_eq!(kinds(&w.pool, "c1").await, vec!["start", "end"]);
}

#[tokio::test]
async fn the_structured_prompt_and_the_resolved_frame_arrive_in_id_order_on_b() {
    let w = world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sb = b.attach("c1", approvals()).await;
    a.sink.bind_turn("t", "c1");
    a.sink.send_start("t", REF).await.unwrap();
    assert!(a.sink.approvals_enabled_for("t").await);
    assert_eq!(
        a.sink.send_approval_request("t", "f1", request(REF)).await,
        RouteOutcome::Delivered,
        "stored for a session on another replica"
    );
    a.sink.send_approval_resolved("t", resolved()).await;
    let end = a
        .sink
        .send_end("t", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(end, RouteOutcome::Buffered);
    assert!(sb.received().is_empty(), "A never sends to B's session");
    assert_eq!(b.active.drain("c1").await.sent, 4);
    assert_eq!(
        sb.received(),
        vec!["start:t", "approval_request", "approval_resolved", "end:t"]
    );
}

#[tokio::test]
// Backstop only: the enqueue itself refuses a current session without approvals (`the_enqueue_refuses_...`); this pins the drain's own
// drop for a row stored before the current session changed.
async fn the_drain_claims_and_drops_an_approval_request_stored_for_a_session_without_approvals() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut s = r.attach("c1", streaming()).await;
    r.active
        .enqueue(
            "c1",
            "t",
            REF,
            FrameKind::ApprovalRequest,
            request(REF).encode_to_vec(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.active.drain("c1").await.sent, 0);
    assert!(s.received().is_empty());
    let state = rows(&w.pool, "c1").await;
    assert_eq!(
        (state[0].1.as_str(), state[0].2.as_str(), state[0].3),
        ("approval_request", "sent", Some(r.id))
    );
}

#[tokio::test]
async fn the_enqueue_refuses_an_approval_request_for_a_current_session_without_approvals() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let _s = r.attach("c1", streaming()).await;
    r.sink.bind_turn("t", "c1");
    assert_eq!(
        r.sink.send_approval_request("t", "f1", request(REF)).await,
        RouteOutcome::Dropped
    );
    assert!(rows(&w.pool, "c1").await.is_empty());
}

#[tokio::test]
async fn redact_reaches_a_session_that_declared_redaction_and_is_claimed_and_dropped_otherwise() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut plain = r.attach("c1", streaming()).await;
    r.sink.bind_turn("t", "c1");
    r.sink.send_redact("t", "c1", REF, "native-1").await;
    assert!(plain.received().is_empty());
    let state = rows(&w.pool, "c1").await;
    assert_eq!(
        (state[0].1.as_str(), state[0].2.as_str(), state[0].3),
        ("redact", "sent", Some(r.id))
    );
    let mut capable = r
        .attach(
            "c1",
            Features {
                redaction: true,
                ..Features::default()
            },
        )
        .await;
    r.sink.send_redact("t", "c1", REF, "native-2").await;
    assert_eq!(capable.received(), vec!["redact"]);
    // No session at all: the row waits for the next attach (a redact needs no session to be stored).
    let c2 = &w.replicas[0];
    c2.sink.bind_turn("u", "c2");
    c2.sink.send_redact("u", "c2", REF, "native-3").await;
    assert_eq!(kinds(&w.pool, "c2").await, vec!["redact"]);
}

#[tokio::test]
async fn single_mode_approval_frames_stay_live_only_and_dropped_without_a_session() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let sink = RegistryOutboundSink::new(r.registry.clone());
    let mut s = r
        .attach(
            "c1",
            Features {
                approvals: true,
                redaction: true,
                streaming: true,
                ..Features::default()
            },
        )
        .await;
    sink.bind_turn("t", "c1");
    sink.bind_turn("u", "c2");
    let gone = r.attach("c2", approvals()).await;
    assert!(r.registry.close_session("c2", gone.local, "test"));
    assert!(sink.approvals_enabled_for("t").await);
    assert_eq!(
        sink.send_approval_request("t", "f1", request(REF)).await,
        RouteOutcome::Delivered
    );
    assert_eq!(
        sink.send_ephemeral_reply("t", "f2", REF, "text").await,
        RouteOutcome::Delivered
    );
    sink.send_approval_resolved("t", resolved()).await;
    sink.send_redact("t", "c1", REF, "native-1").await;
    assert_eq!(
        s.received(),
        vec![
            "approval_request",
            "start:f2",
            "end:f2",
            "approval_resolved",
            "redact"
        ]
    );
    // No session on c2: nothing is delivered and nothing is stored.
    assert_eq!(
        sink.send_approval_request("u", "f3", request(REF)).await,
        RouteOutcome::Dropped
    );
    assert_eq!(
        sink.send_ephemeral_reply("u", "f4", REF, "text").await,
        RouteOutcome::Dropped
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_outbound")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "single mode never writes an approval frame row");
}

/// The sink every other default method of which is the trait's.
struct SyncOnly(bool);

#[async_trait::async_trait]
impl OutboundSink for SyncOnly {
    fn bind_turn(&self, _: &str, _: &str) {}
    async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    fn approvals_enabled(&self, _: &str) -> bool {
        self.0
    }
}

#[tokio::test]
async fn approvals_enabled_for_defaults_to_the_sync_answer() {
    assert!(SyncOnly(true).approvals_enabled_for("t").await);
    assert!(!SyncOnly(false).approvals_enabled_for("t").await);
}

// ---- the gate (`prompt_and_wait`) on the real active sink ----

/// Delivers the approval frames through a real active sink of replica 0 and everything else as a no-op (the gate is what is under test).
struct Gate {
    /// Answers the feature check, the text prompt and the resolution.
    check: Arc<RegistryOutboundSink>,
    /// Sends the structured request (another sink only when a test breaks that one step).
    send: Arc<RegistryOutboundSink>,
    /// A replica that attaches a session without approvals right after the feature check passed (the forced race).
    switch: Mutex<Option<Arc<Replica>>>,
    held: tokio::sync::Mutex<Vec<outbound_world::Attached>>,
}

#[async_trait::async_trait]
impl OutboundSink for Gate {
    fn bind_turn(&self, _: &str, _: &str) {}
    async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn approvals_enabled_for(&self, turn: &str) -> bool {
        self.check.bind_turn(turn, aw::CHAN);
        let enabled = self.check.approvals_enabled_for(turn).await;
        let switch = self.switch.lock().unwrap().take();
        if let Some(r) = switch {
            // The current session changes between the check and the enqueue.
            self.held
                .lock()
                .await
                .push(r.attach(aw::CHAN, streaming()).await);
        }
        enabled
    }
    async fn send_ephemeral_reply(
        &self,
        running: &str,
        fresh: &str,
        conversation_ref: &str,
        text: &str,
    ) -> RouteOutcome {
        self.check.bind_turn(running, aw::CHAN);
        self.check
            .send_ephemeral_reply(running, fresh, conversation_ref, text)
            .await
    }
    async fn send_approval_request(
        &self,
        running: &str,
        fresh: &str,
        msg: ApprovalRequest,
    ) -> RouteOutcome {
        self.send.bind_turn(running, aw::CHAN);
        self.send.send_approval_request(running, fresh, msg).await
    }
    async fn send_approval_resolved(&self, running: &str, msg: ApprovalResolved) {
        self.check.bind_turn(running, aw::CHAN);
        self.check.send_approval_resolved(running, msg).await
    }
}

/// What a gate world keeps alive: its replicas and the shutdown that stops their loops.
#[derive(Default)]
struct Kept {
    replicas: Vec<Arc<Replica>>,
    trigger: Option<Trigger>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Open,
    /// The whole outbox sits on a closed pool.
    Closed,
    /// The feature check reads the live database; the request's enqueue hits a closed pool.
    ClosedAtEnqueue,
    /// Replica 1 attaches a session without approvals right after the check passed.
    SwitchAfterCheck,
}

/// A sink of replica 0's registry whose outbox sits on an already closed pool.
async fn dead_sink(url: &str, first: &Replica) -> Arc<RegistryOutboundSink> {
    let dead = PgPool::connect_lazy(url).unwrap();
    dead.close().await;
    let sink = Arc::new(RegistryOutboundSink::new(first.registry.clone()));
    sink.set_active(ActiveOutbound::new(
        dead,
        first.id,
        first.registry.clone(),
        first.presence.clone(),
    ));
    sink
}

/// A hook that builds `n` replicas on the approvals world's database (instance `chan-1`, every watch halted) and delivers through
/// replica 0's sink, broken as `mode` says.
fn hook(n: usize, mode: Mode, kept: Arc<Mutex<Kept>>) -> OutboundHook {
    Box::new(move |pool, url| {
        Box::pin(async move {
            sqlx::query("UPDATE channel_instance SET credential_ref = $1")
                .bind(HASH)
                .execute(&pool)
                .await
                .unwrap();
            let (trigger, shutdown) = Shutdown::channel();
            let mut replicas = Vec::new();
            for _ in 0..n {
                let r = Arc::new(replica(&pool, &url, LONG, &shutdown).await);
                r.watch.halt_for_test().await;
                replicas.push(r);
            }
            let first = &replicas[0];
            let (check, send) = match mode {
                Mode::Closed => {
                    let d = dead_sink(&url, first).await;
                    (d.clone(), d)
                }
                Mode::ClosedAtEnqueue => (first.sink.clone(), dead_sink(&url, first).await),
                _ => (first.sink.clone(), first.sink.clone()),
            };
            let switch = (mode == Mode::SwitchAfterCheck).then(|| replicas[1].clone());
            let mut k = kept.lock().unwrap();
            k.replicas = replicas;
            k.trigger = Some(trigger);
            Arc::new(Gate {
                check,
                send,
                switch: Mutex::new(switch),
                held: Default::default(),
            }) as Arc<dyn OutboundSink>
        })
    })
}

async fn gate_world(n: usize, mode: Mode) -> (aw::W, Arc<Mutex<Kept>>) {
    let kept = Arc::new(Mutex::new(Kept::default()));
    let w = aw::world_outbound(
        vec![aw::batch("c1"), common::done()],
        Duration::from_secs(60),
        hook(n, mode, kept.clone()),
    )
    .await;
    (w, kept)
}

#[tokio::test]
async fn the_gate_withdraws_the_approval_when_the_outbox_cannot_enqueue_the_prompt() {
    let (w, kept) = gate_world(1, Mode::Closed).await;
    let r = aw::spawn_turn(&w, "c1").await;
    aw::finish(&w, r).await;
    assert_eq!(
        aw::rows(&w.pool).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    assert_eq!(
        aw::audit(&w.pool)
            .await
            .into_iter()
            .map(|a| a.0)
            .collect::<Vec<_>>(),
        vec!["prompt_failed"],
        "the refusal's audit row only, none for the withdrawn approval"
    );
    assert_eq!(aw::sends(&w), 0);
    drop(kept);
}

#[tokio::test]
async fn the_gate_withdraws_when_no_session_is_alive_anywhere() {
    let (w, kept) = gate_world(2, Mode::Open).await;
    let r = aw::spawn_turn(&w, "c1").await;
    aw::finish(&w, r).await;
    assert_eq!(
        aw::rows(&w.pool).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_outbound")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "no prompt row without a session");
    assert_eq!(aw::sends(&w), 0);
    drop(kept);
}

/// The stored `ApprovalRequest` of the instance, once the gate has enqueued it.
async fn stored_request(pool: &PgPool) -> ApprovalRequest {
    const SQL: &str = "SELECT end_frame FROM channel_outbound WHERE kind = 'approval_request' ORDER BY id LIMIT 1";
    until("the approval request row", || async {
        sqlx::query_scalar::<_, Vec<u8>>(SQL)
            .fetch_optional(pool)
            .await
            .unwrap()
            .is_some()
    })
    .await;
    let frame: Vec<u8> = sqlx::query_scalar(SQL).fetch_one(pool).await.unwrap();
    ApprovalRequest::decode(frame.as_slice()).unwrap()
}

#[tokio::test]
async fn a_prompt_enqueued_for_a_session_on_another_replica_answers_delivered_and_the_approval_stays_pending(
) {
    let (w, kept) = gate_world(2, Mode::Open).await;
    let b = kept.lock().unwrap().replicas[1].clone();
    let mut sb = b.attach(aw::CHAN, approvals()).await;
    let r = aw::spawn_turn(&w, "c1").await;
    let req = stored_request(&w.pool).await;
    drop(req);
    // Delivered at the enqueue: the gate keeps waiting on the row, which is still pending; nothing reached B before its drain.
    assert_eq!(aw::rows(&w.pool).await, vec![("pending".to_string(), None)]);
    assert!(sb.received().is_empty());
    assert_eq!(b.active.drain(aw::CHAN).await.sent, 1);
    assert_eq!(sb.received(), vec!["approval_request"]);
    assert_eq!(aw::rows(&w.pool).await, vec![("pending".to_string(), None)]);
    r.handle.abort();
    let _ = r.handle.await;
    drop(kept);
}

#[tokio::test]
// Proves: the owner's gate stores the resolved frame once and it reaches B's session. That the decider never sends rests on
// `conclude_prompt` being the only caller of `send_approval_resolved` (the approvals API has no outbound sink).
async fn the_owner_stores_the_resolved_frame_once_and_it_reaches_b() {
    let (w, kept) = gate_world(2, Mode::Open).await;
    let b = kept.lock().unwrap().replicas[1].clone();
    let mut sb = b.attach(aw::CHAN, approvals()).await;
    let r = aw::spawn_turn(&w, "c1").await;
    let req = stored_request(&w.pool).await;
    let approval = req.approval.unwrap();
    let id = Uuid::parse_str(&approval.id).unwrap();
    until("the approval published", || async {
        w.deps.turn_control.approvals().get(id).is_some()
    })
    .await;
    // The decision comes through the approvals API (any replica's), which has no outbound sink.
    let (status, _) = aw::decide(&w, id, "approve", &approval.arguments_sha256).await;
    assert_eq!(status, 200);
    aw::finish(&w, r).await;
    assert_eq!(aw::sends(&w), 1, "the approved call ran");
    let resolved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_outbound WHERE kind = 'approval_resolved'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(resolved, 1, "the owner's gate sends the resolution once");
    b.active.drain(aw::CHAN).await;
    assert_eq!(sb.received(), vec!["approval_request", "approval_resolved"]);
    drop(kept);
}

#[tokio::test]
async fn the_flag_comes_from_the_session_the_turn_arrived_on_while_it_is_alive_else_the_current_one(
) {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut s1 = r.attach("c1", approvals()).await;
    r.sink.bind_turn("t", "c1");
    r.sink.pin_turn("t", s1.local);
    assert!(r.sink.approvals_enabled_for("t").await, "S1 is current");
    let mut s2 = r.attach("c1", streaming()).await;
    assert!(
        r.sink.approvals_enabled_for("t").await,
        "the turn arrived on S1, which declares approvals, whichever session is current"
    );
    assert_eq!(
        r.sink
            .send_ephemeral_reply("t", "f1", REF, "approve?")
            .await,
        RouteOutcome::Delivered
    );
    assert_eq!(
        s1.received(),
        vec!["start:f1", "end:f1"],
        "on the session it arrived on"
    );
    assert!(s2.received().is_empty());
    // S1 ends (the local mapping is forgotten at once): the turn's frames go to the current session S2, which declares none.
    r.presence.unregister(s1.local);
    assert!(
        !r.sink.approvals_enabled_for("t").await,
        "S2 is current and declares none"
    );
}

#[tokio::test]
async fn the_gate_sends_the_text_prompt_to_the_current_session_without_approvals() {
    let (w, kept) = gate_world(1, Mode::Open).await;
    let r0 = kept.lock().unwrap().replicas[0].clone();
    let _s1 = r0.attach(aw::CHAN, approvals()).await;
    let mut s2 = r0.attach(aw::CHAN, streaming()).await;
    let r = aw::spawn_turn(&w, "c1").await;
    until("the text prompt rows", || async {
        kinds(&w.pool, aw::CHAN).await.len() == 2
    })
    .await;
    assert_eq!(kinds(&w.pool, aw::CHAN).await, vec!["start", "end"]);
    // The rows appear before the drain has sent them: wait for the frames, never read once.
    let mut got = 0;
    until("both frames at S2", || {
        got += s2.received().len();
        let done = got >= 2;
        async move { done }
    })
    .await;
    assert_eq!(got, 2);
    r.handle.abort();
    let _ = r.handle.await;
    drop(kept);
}

#[tokio::test]
async fn a_current_session_switched_after_the_flag_check_makes_the_enqueue_answer_no_session_and_the_gate_withdraws(
) {
    let (w, kept) = gate_world(2, Mode::SwitchAfterCheck).await;
    let b = kept.lock().unwrap().replicas[1].clone();
    let mut sb = b.attach(aw::CHAN, approvals()).await;
    let r = aw::spawn_turn(&w, "c1").await;
    aw::finish(&w, r).await;
    assert_eq!(
        aw::rows(&w.pool).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    assert_eq!(
        kinds(&w.pool, aw::CHAN).await,
        Vec::<String>::new(),
        "nothing was stored"
    );
    assert_eq!(b.active.drain(aw::CHAN).await.sent, 0);
    assert!(sb.received().is_empty());
    drop(kept);
}

#[tokio::test]
async fn an_enqueue_error_on_the_structured_path_withdraws_the_approval() {
    let (w, kept) = gate_world(1, Mode::ClosedAtEnqueue).await;
    let r0 = kept.lock().unwrap().replicas[0].clone();
    let _s = r0.attach(aw::CHAN, approvals()).await;
    let r = aw::spawn_turn(&w, "c1").await;
    aw::finish(&w, r).await;
    assert_eq!(
        aw::rows(&w.pool).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    assert_eq!(kinds(&w.pool, aw::CHAN).await, Vec::<String>::new());
    drop(kept);
}

#[tokio::test]
async fn a_secret_as_the_first_message_of_a_new_conversation_has_its_redact_delivered() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut s = r
        .attach(
            "c1",
            Features {
                redaction: true,
                ..Features::default()
            },
        )
        .await;
    r.sink.bind_turn("t", "c1");
    // The conversation row is created only when a turn is admitted, after the `/secret` branch has redacted.
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM conversation WHERE conversation_ref = 'first-message'"
        )
        .fetch_one(&w.pool)
        .await
        .unwrap()
            == 0
    );
    assert_eq!(
        r.sink
            .send_redact("t", "c1", "first-message", "native-1")
            .await,
        RouteOutcome::Delivered
    );
    assert_eq!(s.received(), vec!["redact"]);
}

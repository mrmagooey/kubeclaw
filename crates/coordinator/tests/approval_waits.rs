//! The owner's gate waits on the approval row (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12; plan R8 task 4). Two coordinator
//! processes ("A" runs the gated turn, "B" is a peer with its own `TurnControl` and admin listener) share one database; a decision on B
//! reaches A's gate only through the row, the `kc_approval` notification or A's poll. Races are forced with held row locks, never timed.

mod common;

use std::time::Duration;

use common::approvals_world::*;
use common::{done, result_text};
use kubeclaw_coordinator::turn::approval::ApprovalEvent;
use kubeclaw_coordinator::turn::approval_wait::{ApprovalWaits, Waited};
use kubeclaw_coordinator::turn::control::{Canceller, Owner};
use kubeclaw_store::approval_request::{self as ar, Check, Decider, LiveOutcome};
use serde_json::json;
use uuid::Uuid;

/// Process-global state (the insert and expiry-write hooks, the metrics) is shared by every test of this file.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const HOUR: Duration = Duration::from_secs(3600);
const DECLINED: &str = "The user declined this tool call.";
const OPERATOR: &str = "An operator declined this tool call.";
const EXPIRED: &str = "This tool call was not approved before the approval request expired.";

fn script() -> Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>> {
    vec![batch("c1"), done()]
}

/// A wired control (signal bus on the database, waiters with `poll`) and a peer process.
async fn wired(poll: Duration, bus: bool, timeout: Duration) -> (W, Peer) {
    let w = world_wired(script(), timeout, Wiring { poll, bus }).await;
    let b = peer(&w).await;
    (w, b)
}

/// Finishes the turn within `within`, so a gate that never woke fails the test instead of hanging it.
async fn finish_within(w: &W, r: Running, within: Duration) {
    tokio::time::timeout(within, finish(w, r))
        .await
        .expect("the gate never learned of the decision");
}

async fn count_events(w: &W, id: Uuid, kind: &str) -> usize {
    events_of(&w.pool, id)
        .await
        .iter()
        .filter(|(k, _)| k == kind)
        .count()
}

#[tokio::test]
async fn a_decision_on_b_wakes_a_waiter_before_its_poll() {
    let _s = SERIAL.lock().await;
    let (w, b) = wired(HOUR, true, Duration::from_secs(60)).await;
    let (r, id, sha) = start(&w, "c1").await;
    let (status, v) = b.decide(id, "approve", &sha).await;
    assert_eq!(
        (status, v["status"].as_str()),
        (200, Some("approved")),
        "{v}"
    );
    // The poll is an hour: only the `kc_approval` notification can wake the gate.
    finish_within(&w, r, Duration::from_secs(10)).await;
    assert_eq!(sends(&w), 1, "the tool ran");
    assert_eq!(
        rows(&w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))]
    );
    assert_eq!(
        audit(&w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))]
    );
}

#[tokio::test]
async fn a_decision_on_b_is_found_by_a_poll_when_notifications_are_dropped() {
    let _s = SERIAL.lock().await;
    // No bus at all: every notification is dropped.
    let (w, b) = wired(Duration::from_millis(300), false, Duration::from_secs(60)).await;
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    finish_within(&w, r, Duration::from_secs(10)).await;
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn a_dead_dispatcher_costs_latency_only() {
    let _s = SERIAL.lock().await;
    let (w, b) = wired(Duration::from_millis(500), true, Duration::from_secs(60)).await;
    let (r, id, sha) = start(&w, "c1").await;
    w.wired.as_ref().expect("wired").waits.abort_dispatcher();
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    finish_within(&w, r, Duration::from_secs(10)).await;
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn a_decision_committed_before_the_gate_first_reads_is_served_by_that_read() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &ar::NewApproval {
            id,
            principal: w.alice.0,
            turn_id: "t".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "c1".into(),
            tool: "mail__send".into(),
            source: json!({}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    let fields = kubeclaw_coordinator::turn::approval_decide::Fields::of(
        kubeclaw_coordinator::turn::approval::Decision::Approve,
        &kubeclaw_coordinator::turn::approval::Surface::Api,
        "",
    );
    let sha = "ab".repeat(32);
    let live = fields.live(
        id,
        Decider::Owner(w.alice.0),
        Check::Api {
            principal: w.alice.0,
        },
        Some(&sha),
    );
    assert!(matches!(
        ar::decide_live(&w.pool, &live).await.unwrap(),
        LiveOutcome::Decided(_)
    ));
    // No bus, an hour's poll and no wake: only the first read can find it.
    let waits = ApprovalWaits::poll_only(w.pool.clone(), HOUR);
    let deadline = tokio::time::Instant::now() + HOUR;
    match tokio::time::timeout(Duration::from_secs(5), waits.wait_decision(id, deadline))
        .await
        .expect("the first read served it")
    {
        Waited::Settled(s) => assert_eq!(
            (s.state.as_str(), s.resolution.as_deref()),
            ("approved", Some("api"))
        ),
        Waited::Deadline => panic!("the decision was missed"),
    }
    assert_eq!(waits.registered(), 0, "a finished wait deregisters");
}

#[tokio::test]
async fn a_denial_on_b_is_declined_and_an_admin_deny_is_operator_denied_with_the_audit_reasons_unchanged(
) {
    let _s = SERIAL.lock().await;
    let w = world_wired(
        vec![batch("c1"), done(), batch("c2"), done()],
        Duration::from_secs(60),
        Wiring {
            poll: HOUR,
            bus: true,
        },
    )
    .await;
    let b = peer(&w).await;
    let admin = admin_with(&w, "op", "admin").await;
    let (r1, id1, sha1) = start(&w, "c1").await;
    let (status, v) = b.decide(id1, "deny", &sha1).await;
    assert_eq!(
        (status, v["status"].as_str(), v["resolution"].as_str()),
        (200, Some("denied"), Some("api")),
        "{v}"
    );
    finish_within(&w, r1, Duration::from_secs(10)).await;
    assert_eq!(result_text(&w.llm.requests()[1], "c1"), DECLINED);
    let (r2, id2, _) = start(&w, "c2").await;
    let (status, v) = b.admin_deny(&admin, id2).await;
    assert_eq!(
        (status, v["status"].as_str(), v["resolution"].as_str()),
        (200, Some("denied"), Some("admin")),
        "{v}"
    );
    finish_within(&w, r2, Duration::from_secs(10)).await;
    assert_eq!(result_text(&w.llm.requests()[3], "c2"), OPERATOR);
    let audit = audit(&w.pool).await;
    assert_eq!(audit.len(), 2);
    assert_eq!(
        (audit[0].0.as_str(), audit[0].1.as_deref()),
        ("declined", Some("api"))
    );
    assert_eq!(audit[1].0, "operator_denied");
    assert!(
        audit[1]
            .1
            .as_deref()
            .is_some_and(|v| v.starts_with("admin:")),
        "{audit:?}"
    );
    assert_eq!(sends(&w), 0);
}

/// Holds the approval row: the next writers of it queue behind this transaction.
async fn hold_row(w: &W, id: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[tokio::test]
async fn a_deadline_expires_through_the_row_and_a_decision_that_won_first_is_honoured() {
    let _s = SERIAL.lock().await;
    for decider_first in [true, false] {
        // Four seconds: long enough to queue the decider before the deadline, short enough to keep the test brief.
        let (w, b) = wired(HOUR, true, Duration::from_secs(4)).await;
        let (r, id, sha) = start(&w, "c1").await;
        let tx = hold_row(&w, id).await;
        let decide = {
            let b = b.clone();
            move || tokio::spawn(async move { b.decide(id, "approve", &sha).await })
        };
        let decided = if decider_first {
            // The decider queues first; the deadline passes; the gate's expiry write queues behind it.
            let d = decide();
            wait_blocked(&w.pool, 1).await;
            wait_blocked(&w.pool, 2).await;
            d
        } else {
            // The deadline passes with the row held: the expiry write queues first; the decider queues behind it.
            wait_blocked(&w.pool, 1).await;
            let d = decide();
            wait_blocked(&w.pool, 2).await;
            d
        };
        tx.rollback().await.unwrap();
        let (status, v) = decided.await.unwrap();
        finish_within(&w, r, Duration::from_secs(10)).await;
        let resolved = events_of(&w.pool, id)
            .await
            .into_iter()
            .filter(|(k, _)| k == "resolved")
            .count();
        assert_eq!(
            resolved, 1,
            "one resolution event, decider_first={decider_first}"
        );
        let audit = audit(&w.pool).await;
        assert_eq!(
            audit.len(),
            1,
            "one audit row, decider_first={decider_first}: {audit:?}"
        );
        if decider_first {
            assert_eq!(
                (status, v["status"].as_str()),
                (200, Some("approved")),
                "{v}"
            );
            assert_eq!(
                rows(&w.pool).await,
                vec![("approved".to_string(), Some("api".to_string()))]
            );
            assert_eq!(
                (audit[0].0.as_str(), sends(&w)),
                ("approved", 1),
                "the tool ran: the decision won"
            );
        } else {
            assert_eq!(
                (status, v["code"].as_str(), v["status"].as_str()),
                (409, Some("not_pending"), Some("expired")),
                "{v}"
            );
            assert_eq!(
                rows(&w.pool).await,
                vec![("expired".to_string(), Some("timeout".to_string()))]
            );
            assert_eq!(
                (audit[0].0.as_str(), sends(&w)),
                ("expired", 0),
                "the tool did not run: the deadline won"
            );
            assert_eq!(result_text(&w.llm.requests()[1], "c1"), EXPIRED);
        }
    }
}

#[tokio::test]
async fn a_cancelled_turn_cancels_a_pending_row_and_announces_it_once() {
    let _s = SERIAL.lock().await;
    let w = world(script()).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let (r, id, _) = start(&w, "c1").await;
    let report = w.deps.turn_control.cancel_for_owner(
        &key("c1"),
        &Owner::new(w.alice, NATIVE),
        Canceller::Principal(w.alice),
    );
    assert!(report.running);
    finish(&w, r).await;
    assert_eq!(
        settled_rows(&w.pool).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    let mut seen = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
        seen.push(match ev {
            ApprovalEvent::Created(v) => ("created", v.id),
            ApprovalEvent::Resolved(v) => ("resolved", v.id),
        });
    }
    assert_eq!(
        seen,
        vec![("created", id), ("resolved", id)],
        "one Resolved, no more"
    );
    assert_eq!(count_events(&w, id, "resolved").await, 1);
}

#[tokio::test]
async fn cancel_on_drop_after_a_remote_decision_announces_nothing() {
    let _s = SERIAL.lock().await;
    // A learns of nothing (no bus, an hour's poll): the gate is dropped before it reads the decision B committed.
    let (w, b) = wired(HOUR, false, Duration::from_secs(60)).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    let report = w.deps.turn_control.cancel_for_owner(
        &key("c1"),
        &Owner::new(w.alice, NATIVE),
        Canceller::Principal(w.alice),
    );
    assert!(report.running);
    finish(&w, r).await;
    assert_eq!(sends(&w), 0, "the dropped gate never ran the tool");
    assert_eq!(
        rows(&w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))],
        "the decision stands"
    );
    // The stream shows the approval and its decision only: no false `cancelled`.
    assert_eq!(
        events_of(&w.pool, id).await,
        vec![
            ("created".to_string(), Some("pending".to_string())),
            ("resolved".to_string(), Some("approved".to_string()))
        ]
    );
    let mut hub = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
        hub.push(matches!(ev, ApprovalEvent::Created(_)));
    }
    assert_eq!(
        hub,
        vec![true],
        "the owner's hub saw Created and announced no Resolved for a row it did not change"
    );
}

#[tokio::test]
async fn a_decision_racing_the_turns_cancel_has_one_winner_and_the_tool_does_not_run_when_cancel_won(
) {
    let _s = SERIAL.lock().await;
    for cancel_first in [true, false] {
        let (w, b) = wired(HOUR, true, Duration::from_secs(60)).await;
        let mut events = w.deps.turn_control.approvals().subscribe();
        let (r, id, sha) = start(&w, "c1").await;
        let tx = hold_row(&w, id).await;
        let cancel = || {
            let report = w.deps.turn_control.cancel_for_owner(
                &key("c1"),
                &Owner::new(w.alice, NATIVE),
                Canceller::Principal(w.alice),
            );
            assert!(report.running);
        };
        let decide = {
            let b = b.clone();
            move || tokio::spawn(async move { b.decide(id, "approve", &sha).await })
        };
        let decided = if cancel_first {
            cancel();
            wait_blocked(&w.pool, 1).await;
            let d = decide();
            wait_blocked(&w.pool, 2).await;
            d
        } else {
            let d = decide();
            wait_blocked(&w.pool, 1).await;
            cancel();
            wait_blocked(&w.pool, 2).await;
            d
        };
        tx.rollback().await.unwrap();
        let (status, v) = decided.await.unwrap();
        finish(&w, r).await;
        assert_eq!(
            sends(&w),
            0,
            "the gate was cancelled: the tool never ran, whoever won the row"
        );
        assert_eq!(
            count_events(&w, id, "resolved").await,
            1,
            "one winner, one event, cancel_first={cancel_first}"
        );
        let mut hub_resolved = 0;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await
        {
            hub_resolved += usize::from(matches!(ev, ApprovalEvent::Resolved(_)));
        }
        if cancel_first {
            assert_eq!(
                (status, v["code"].as_str(), v["status"].as_str()),
                (409, Some("not_pending"), Some("cancelled")),
                "{v}"
            );
            assert_eq!(
                settled_rows(&w.pool).await,
                vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
            );
            assert_eq!(
                hub_resolved, 1,
                "the cancel that changed the row announced it"
            );
        } else {
            assert_eq!(
                (status, v["status"].as_str()),
                (200, Some("approved")),
                "{v}"
            );
            assert_eq!(
                settled_rows(&w.pool).await,
                vec![("approved".to_string(), Some("api".to_string()))]
            );
            assert_eq!(hub_resolved, 0, "the cancel that lost announced nothing");
        }
    }
}

async fn insert_turn(w: &W, id: Uuid, owner: Uuid, admitted_by: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, admitted_by) \
         VALUES ($1, 'inbound', $2, 'c1', $3, 'queued', $4, now() + interval '1 minute', $5)",
    )
    .bind(id)
    .bind(CHAN)
    .bind(w.alice.0)
    .bind(owner)
    .bind(admitted_by)
    .execute(&w.pool)
    .await
    .unwrap();
}

fn pending_row(w: &W, turn: &str, expires_in: chrono::Duration) -> ar::NewApproval {
    ar::NewApproval {
        id: Uuid::new_v4(),
        principal: w.alice.0,
        turn_id: turn.into(),
        channel_instance: CHAN.into(),
        conversation_ref: "c1".into(),
        tool: "mail__send".into(),
        source: json!({}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "cd".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + expires_in,
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

#[tokio::test]
async fn a_pending_row_of_a_dead_owner_is_cancelled_by_recovery_and_a_late_decision_is_refused() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    // An unattributable leftover: pending, long past its deadline (nothing is waiting on it any more).
    let row = pending_row(&w, "gone-turn", -chrono::Duration::seconds(120));
    ar::insert(&w.pool, &row).await.unwrap();
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        events_of(&w.pool, row.id).await,
        vec![
            ("created".to_string(), Some("pending".to_string())),
            ("resolved".to_string(), Some("cancelled".to_string()))
        ]
    );
    let (status, v) = decide(&w, row.id, "approve", &row.arguments_sha256).await;
    assert_eq!(
        (status, v["code"].as_str(), v["status"].as_str()),
        (409, Some("not_pending"), Some("cancelled")),
        "{v}"
    );
    assert_eq!(
        rows(&w.pool).await,
        vec![(
            "cancelled".to_string(),
            Some("coordinator_restart".to_string())
        )]
    );
}

#[tokio::test]
async fn recovery_ownership_uses_owner_instance_not_admitted_by() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let (admitter, claimer) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = Uuid::new_v4();
    // A queued turn admitted by one replica and claimed by another belongs to the claimer.
    insert_turn(&w, turn, claimer, Some(admitter)).await;
    let row = pending_row(&w, &turn.to_string(), chrono::Duration::minutes(5));
    ar::insert(&w.pool, &row).await.unwrap();
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[admitter], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(
        n, 0,
        "the dead admitter owns nothing of a turn another replica claimed"
    );
    assert_eq!(rows(&w.pool).await, vec![("pending".to_string(), None)]);
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[claimer], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1, "the dead claimer's approval is cancelled");
    assert_eq!(
        ar::owner_of_approval(&w.pool, row.id).await.unwrap(),
        Some(claimer)
    );
}

#[tokio::test]
async fn an_approved_tool_never_runs_without_a_committed_approved_row() {
    use kubeclaw_coordinator::turn::approval_wait::set_test_expiry_grace;
    let _s = SERIAL.lock().await;
    set_test_expiry_grace(Some((
        Duration::from_millis(600),
        Duration::from_millis(100),
    )));
    // B commits an approval A cannot read: A's pool is closed (a database that fails every read and write).
    let (w, b) = wired(HOUR, false, Duration::from_secs(2)).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    let url = w._g.url().to_string();
    w.pool.close().await;
    // The gate reads nothing and writes nothing at its deadline, and keeps trying for the grace; then the outcome is UNKNOWN: it never
    // proceeds, never claims `expired` (the row says approved), and announces nothing.
    tokio::time::timeout(Duration::from_secs(20), r.handle)
        .await
        .expect("the gate ended after its grace")
        .unwrap()
        .expect("run_turn");
    set_test_expiry_grace(None);
    assert_eq!(sends(&w), 0, "no read of `approved`, no tool run");
    assert_eq!(
        w.llm.requests().len(),
        1,
        "an internal error ends the turn: the model was never shown an `expired` result"
    );
    let mut resolved = 0;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
        resolved += usize::from(matches!(ev, ApprovalEvent::Resolved(_)));
    }
    assert_eq!(
        resolved, 0,
        "no Resolved(expired) is announced for a row that may say otherwise"
    );
    let fresh = sqlx::PgPool::connect(&url).await.unwrap();
    assert_eq!(
        rows(&fresh).await,
        vec![("approved".to_string(), Some("api".to_string()))],
        "the row itself says approved"
    );
}

#[tokio::test]
async fn a_read_that_fails_twice_and_then_succeeds_within_the_grace_runs_the_tool() {
    use kubeclaw_coordinator::turn::approval_wait::{
        set_test_expiry_grace, set_test_read_failures,
    };
    let _s = SERIAL.lock().await;
    set_test_expiry_grace(Some((Duration::from_secs(5), Duration::from_millis(50))));
    // No bus, an hour's poll: A learns of B's approval only at its deadline, where its expiry write loses and the first two reads fail.
    let (w, b) = wired(HOUR, false, Duration::from_secs(2)).await;
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    set_test_read_failures(2);
    finish_within(&w, r, Duration::from_secs(20)).await;
    set_test_expiry_grace(None);
    assert_eq!(
        sends(&w),
        1,
        "the third read found `approved` inside the grace: the tool ran"
    );
    assert_eq!(
        rows(&w.pool).await,
        vec![("approved".to_string(), Some("api".to_string()))]
    );
}

#[tokio::test]
async fn the_activity_hub_sees_created_once_and_resolved_once_on_the_owner() {
    let _s = SERIAL.lock().await;
    // A decision on B: the owner's gate announces it, once.
    let (w, b) = wired(HOUR, true, Duration::from_secs(60)).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(b.decide(id, "approve", &sha).await.0, 200);
    finish_within(&w, r, Duration::from_secs(10)).await;
    let mut seen = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
        seen.push(match ev {
            ApprovalEvent::Created(v) => ("created", v.id),
            ApprovalEvent::Resolved(v) => ("resolved", v.id),
        });
    }
    assert_eq!(seen, vec![("created", id), ("resolved", id)]);
    // A decision on the owner's own process: the decider announces, and the gate does not repeat it.
    let w = world(script()).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    let mut seen = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
        seen.push(match ev {
            ApprovalEvent::Created(v) => ("created", v.id),
            ApprovalEvent::Resolved(v) => ("resolved", v.id),
        });
    }
    assert_eq!(seen, vec![("created", id), ("resolved", id)]);
}

#[tokio::test]
async fn the_foreground_gate_still_registers_before_it_prompts_and_a_collision_fails_closed() {
    use kubeclaw_coordinator::turn::approval_row::set_test_insert_delay;
    let _s = SERIAL.lock().await;
    // Registered before the prompt: when the frame arrives the entry exists, and (the row insert being delayed) is not yet published.
    let w = world(script()).await;
    set_test_insert_delay(Some(Duration::from_millis(500)));
    let n = w.sink.requests.lock().unwrap().len();
    let r = spawn_turn(&w, "c1").await;
    let frame = tokio::time::timeout(HANG, async {
        loop {
            if let Some(f) = w.sink.requests.lock().unwrap().get(n) {
                return f.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the frame arrived");
    set_test_insert_delay(None);
    let approval = frame.approval.unwrap();
    let (id, real_sha) = (
        Uuid::parse_str(&approval.id).unwrap(),
        approval.arguments_sha256,
    );
    assert!(
        w.deps.turn_control.approvals().registered(id),
        "registered before the prompt reached the user"
    );
    assert_eq!(
        rows(&w.pool).await,
        vec![("pending".to_string(), None)],
        "the row exists before the prompt is shown"
    );
    tokio::time::timeout(HANG, async {
        while w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the row appeared and the entry was published");
    assert_eq!(decide(&w, id, "deny", &real_sha).await.0, 200);
    finish(&w, r).await;

    // A collision: the slot already holds a pending entry, so the gate refuses without prompting.
    let w = world(script()).await;
    let mut view = kubeclaw_coordinator::turn::approval::ApprovalView {
        announced: false,
        decided_by: None,
        started_via: None,
        parent_task: None,
        id: Uuid::new_v4(),
        principal: w.alice,
        state: kubeclaw_coordinator::turn::approval::ApprovalState::Pending,
        resolution: None,
        tool: "mail__send".into(),
        source: json!({}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "0".repeat(64),
        turn_id: "other".into(),
        channel_instance: CHAN.into(),
        conversation_ref: "c1".into(),
        created_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now(),
        decided_at: None,
        rationale: None,
        agent_run: None,
        parked: false,
    };
    view.expires_at = chrono::Utc::now() + chrono::Duration::hours(1);
    let held = w
        .deps
        .turn_control
        .approvals()
        .register(&key("c1"), view, "{}".into(), HOUR)
        .expect("the slot is free");
    let r = spawn_turn(&w, "c1").await;
    tokio::time::timeout(HANG, r.handle)
        .await
        .expect("turn hung")
        .unwrap()
        .expect("run_turn");
    assert!(
        w.deps.turn_control.approvals().pending(&key("c1")),
        "the other entry is untouched"
    );
    drop(held);
    assert!(
        w.sink.requests.lock().unwrap().is_empty(),
        "no prompt was delivered"
    );
    assert_eq!(sends(&w), 0);
    assert!(rows(&w.pool).await.is_empty(), "no row was written");
    assert_eq!(
        result_text(&w.llm.requests()[1], "c1"),
        "The approval request could not be delivered to the user, so the tool call was not run."
    );
}

//! The approval row task (docs/specs/2026-11-20-v2-structured-approvals.md section 4.3, step 3): one task owns a row from
//! insert to resolution, so an update can never overtake the insert.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalState, ApprovalView, Resolution};
use kubeclaw_coordinator::turn::approval_row::{
    run_approval_pruner, set_test_insert_delay, set_test_resolve_panic, spawn_row_task, RowResolution, APPROVAL_RETENTION_DAYS,
};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::oneshot;
use uuid::Uuid;

const TOOL: &str = "mail__send";

struct Fixture {
    new: NewApproval,
    view: ApprovalView,
}

fn fixture() -> Fixture {
    let principal = Uuid::new_v4();
    let id = Uuid::new_v4();
    let expires_at = Utc::now() + chrono::Duration::minutes(2);
    let new = NewApproval {
        id,
        principal,
        turn_id: "turn-1".into(),
        channel_instance: "chan-1".into(),
        conversation_ref: "conv-1".into(),
        tool: TOOL.into(),
        source: json!({"kind": "registry"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at,
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    let view = ApprovalView {
        announced: false,
        id,
        principal: PrincipalId(principal),
        state: ApprovalState::Pending,
        resolution: None,
        tool: TOOL.into(),
        source: json!({"kind": "registry"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        turn_id: "turn-1".into(),
        channel_instance: "chan-1".into(),
        conversation_ref: "conv-1".into(),
        created_at: Utc::now(),
        expires_at,
        decided_at: None,
        agent_run: None,
        parked: false,
        decided_by: None,
    };
    Fixture { new, view }
}

fn resolution(
    base: &ApprovalView,
    state: ApprovalState,
    resolution: Resolution,
    audit_reason: &'static str,
    via: &str,
) -> (RowResolution, oneshot::Receiver<bool>) {
    let (done, rx) = oneshot::channel();
    (
        RowResolution {
            state,
            resolution,
            audit_reason,
            via: via.to_string(),
            by: None,
            view: ApprovalView { state, resolution: Some(resolution), decided_at: Some(Utc::now()), ..base.clone() },
            ack: None,
            done,
        },
        rx,
    )
}

async fn row(pool: &PgPool, id: Uuid) -> ar::ApprovalRow {
    ar::get(pool, id).await.unwrap().expect("row")
}

async fn audit_rows(pool: &PgPool) -> Vec<(String, String, String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT resource, verdict, reason, via, turn_id FROM authz_audit ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn approve_records_row_and_audit_together() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    let (r, done) = resolution(&f.view, ApprovalState::Approved, Resolution::Api, "approved", "api");
    t.resolve.send(r).ok().unwrap();
    assert!(done.await.unwrap());
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("approved", Some("api")));
    assert!(got.decided_at.is_some());
    let audit = audit_rows(&pool).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, format!("approval:{TOOL}"));
    assert_eq!(audit[0].1, "allow");
    assert_eq!(audit[0].2, "approved");
    assert_eq!(audit[0].3.as_deref(), Some("api"));
    assert_eq!(audit[0].4.as_deref(), Some("turn-1"));
}

#[tokio::test]
async fn deny_expire_and_cancel_states_and_resolutions() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let cases = [
        (ApprovalState::Denied, Resolution::Channel, "declined", "denied", "channel", "deny"),
        (ApprovalState::Expired, Resolution::Timeout, "expired", "expired", "timeout", "deny"),
        (ApprovalState::Denied, Resolution::Admin, "operator_denied", "denied", "admin", "deny"),
    ];
    for (state, res, reason, want_state, want_res, verdict) in cases {
        let f = fixture();
        let tc = Arc::new(TurnControl::default());
        let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
        t.inserted.await.unwrap().unwrap();
        let (r, done) = resolution(&f.view, state, res, reason, "x");
        t.resolve.send(r).ok().unwrap();
        assert!(done.await.unwrap(), "{reason}");
        let got = row(&pool, f.view.id).await;
        assert_eq!((got.state.as_str(), got.resolution.as_deref()), (want_state, Some(want_res)));
        let last = audit_rows(&pool).await.pop().unwrap();
        assert_eq!((last.1.as_str(), last.2.as_str()), (verdict, reason));
    }
}

#[tokio::test]
async fn cancel_during_row_insert_never_leaves_pending() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let mut events = tc.approvals().subscribe();
    struct ClearDelay;
    impl Drop for ClearDelay {
        fn drop(&mut self) {
            set_test_insert_delay(None);
        }
    }
    let _clear = ClearDelay;
    set_test_insert_delay(Some(Duration::from_millis(300)));
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc.clone());
    drop(t);
    set_test_insert_delay(None);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(r) = ar::get(&pool, f.view.id).await.unwrap() {
            assert!(
                r.state == "pending" || r.state == "cancelled",
                "unexpected state {}",
                r.state
            );
            if r.state == "cancelled" {
                assert_eq!(r.resolution.as_deref(), Some("turn_cancelled"));
                break;
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "row never left pending");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
        Ok(Ok(ApprovalEvent::Resolved(v))) => {
            assert_eq!(v.id, f.view.id);
            assert_eq!(v.state, ApprovalState::Cancelled);
            assert_eq!(v.resolution, Some(Resolution::TurnCancelled));
            assert!(v.decided_at.is_some());
        }
        other => panic!("expected Resolved, got {other:?}"),
    }
}

#[tokio::test]
async fn dropping_resolve_after_insert_marks_turn_cancelled_without_audit() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let mut events = tc.approvals().subscribe();
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    drop(t.resolve);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), events.recv()).await,
        Ok(Ok(ApprovalEvent::Resolved(_)))
    ));
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("cancelled", Some("turn_cancelled")));
    assert!(audit_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn row_insert_failure_is_reported_on_inserted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("DROP TABLE approval_request CASCADE").execute(&pool).await.unwrap();
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view, TOOL.into(), tc);
    assert!(t.inserted.await.unwrap().is_err());
}

async fn break_audit(pool: &PgPool) {
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_x").execute(pool).await.unwrap();
}

#[tokio::test]
async fn approved_record_failure_marks_record_failed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    break_audit(&pool).await;
    let (r, done) = resolution(&f.view, ApprovalState::Approved, Resolution::Api, "approved", "api");
    t.resolve.send(r).ok().unwrap();
    assert!(!done.await.unwrap());
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("cancelled", Some("record_failed")));
}

/// A resolution carrying an ack; the `done` receiver is dropped at once, as a cancelled turn would.
fn resolution_with_ack(
    base: &ApprovalView,
    state: ApprovalState,
    res: Resolution,
) -> (RowResolution, oneshot::Receiver<kubeclaw_coordinator::turn::approval::Recorded>) {
    let (mut r, _done_rx) = resolution(base, state, res, "approved", "api");
    let (ack, ack_rx) = oneshot::channel();
    r.ack = Some(ack);
    (r, ack_rx)
}

#[tokio::test]
async fn the_row_task_announces_and_acks_even_if_the_gate_is_gone() {
    use kubeclaw_coordinator::turn::approval::Recorded;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let mut events = tc.approvals().subscribe();
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    let (r, ack) = resolution_with_ack(&f.view, ApprovalState::Approved, Resolution::Api);
    t.resolve.send(r).ok().unwrap();
    let got = tokio::time::timeout(Duration::from_secs(30), ack).await.expect("ack hung").expect("ack dropped");
    let Recorded::Resolved(v) = got else { panic!("expected Resolved") };
    assert_eq!((v.state, v.resolution), (ApprovalState::Approved, Some(Resolution::Api)));
    let ev = tokio::time::timeout(Duration::from_secs(30), events.recv()).await.expect("no event").unwrap();
    let ApprovalEvent::Resolved(v) = ev else { panic!("expected Resolved event") };
    assert_eq!(v.state, ApprovalState::Approved);
    assert!(events.try_recv().is_err(), "exactly one Resolved event");
}

#[tokio::test]
async fn an_uncommitted_approval_is_announced_and_acked_as_record_failed() {
    use kubeclaw_coordinator::turn::approval::Recorded;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let mut events = tc.approvals().subscribe();
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    break_audit(&pool).await;
    let (r, ack) = resolution_with_ack(&f.view, ApprovalState::Approved, Resolution::Api);
    t.resolve.send(r).ok().unwrap();
    let got = tokio::time::timeout(Duration::from_secs(30), ack).await.expect("ack hung").expect("ack dropped");
    let Recorded::Resolved(v) = got else { panic!("expected Resolved") };
    assert_eq!((v.state, v.resolution), (ApprovalState::Cancelled, Some(Resolution::RecordFailed)));
    let ev = tokio::time::timeout(Duration::from_secs(30), events.recv()).await.expect("no event").unwrap();
    let ApprovalEvent::Resolved(v) = ev else { panic!("expected Resolved event") };
    assert_eq!((v.state, v.resolution), (ApprovalState::Cancelled, Some(Resolution::RecordFailed)));
}

#[tokio::test]
async fn denied_record_failure_still_resolves_the_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    break_audit(&pool).await;
    let (r, done) = resolution(&f.view, ApprovalState::Denied, Resolution::Channel, "declined", "channel:chan-1");
    t.resolve.send(r).ok().unwrap();
    assert!(!done.await.unwrap());
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("denied", Some("channel")));
}

/// HA R3: nothing sweeps every pending row at startup any more. `cancel_pending_for_dead_owners` (run by recovery; the per-owner
/// attribution is covered by `turn_resume_recovery.rs` and the store's `dead_owner_claim.rs`) cancels a row that names no owner only once
/// it is stale.
#[tokio::test]
async fn cancel_pending_for_dead_owners_is_the_only_startup_cancel() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    ar::insert(&pool, &f.new).await.unwrap();
    let n = ar::cancel_pending_for_dead_owners(&pool, &[], ar::STALE_PENDING_AFTER).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(row(&pool, f.view.id).await.state, "pending", "a live, unattributed row survives");
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '31 seconds' WHERE id = $1")
        .bind(f.view.id)
        .execute(&pool)
        .await
        .unwrap();
    let n = ar::cancel_pending_for_dead_owners(&pool, &[], ar::STALE_PENDING_AFTER).await.unwrap();
    assert_eq!(n, 1);
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("cancelled", Some("coordinator_restart")));
}

#[test]
fn pruner_constant_is_30_days() {
    assert_eq!(APPROVAL_RETENTION_DAYS, 30);
    // The loop is referenced so a signature change is caught here.
    let _ = run_approval_pruner;
}

#[tokio::test]
async fn a_panic_while_writing_the_resolution_still_closes_the_row() {
    for (state, want_res) in [(ApprovalState::Approved, "record_failed"), (ApprovalState::Denied, "turn_cancelled")] {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let f = fixture();
        let tc = Arc::new(TurnControl::default());
        let mut events = tc.approvals().subscribe();
        let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
        t.inserted.await.unwrap().unwrap();
        set_test_resolve_panic(Some(f.view.id));
        let (r, done) = resolution(&f.view, state, Resolution::Api, "x", "api");
        t.resolve.send(r).ok().unwrap();
        // The panic drops `done`: not committed.
        assert!(done.await.is_err());
        set_test_resolve_panic(None);
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Ok(ApprovalEvent::Resolved(v))) => {
                assert_eq!(v.state, ApprovalState::Cancelled);
                assert_eq!(v.resolution.map(|r| r.as_str()), Some(want_res));
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
        let got = row(&pool, f.view.id).await;
        assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("cancelled", Some(want_res)));
        assert!(audit_rows(&pool).await.is_empty());
    }
}

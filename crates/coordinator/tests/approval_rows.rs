//! The approval row task (docs/specs/2026-11-20-v2-structured-approvals.md section 4.3, step 3): one task owns a row from
//! insert to resolution, so an update can never overtake the insert.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalState, ApprovalView, Resolution};
use kubeclaw_coordinator::turn::approval_row::{run_approval_pruner, set_test_insert_delay, spawn_row_task, RowExpiry, APPROVAL_RETENTION_DAYS};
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
        started_via: None,
        parent_task: None,
    };
    Fixture { new, view }
}

fn expiry(via: &str) -> (RowExpiry, oneshot::Receiver<bool>) {
    let (done, rx) = oneshot::channel();
    (RowExpiry { via: via.to_string(), budget_end: tokio::time::Instant::now() + Duration::from_secs(1), done }, rx)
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
async fn expiry_records_row_and_audit_together() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    let (r, done) = expiry("channel:chan-1");
    t.resolve.send(r).ok().unwrap();
    assert!(done.await.unwrap());
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("expired", Some("timeout")));
    assert!(got.decided_at.is_some());
    let audit = audit_rows(&pool).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, format!("approval:{TOOL}"));
    assert_eq!((audit[0].1.as_str(), audit[0].2.as_str()), ("deny", "expired"));
    assert_eq!(audit[0].3.as_deref(), Some("channel:chan-1"));
    assert_eq!(audit[0].4.as_deref(), Some("turn-1"));
}

#[tokio::test]
async fn an_expiry_that_lost_to_a_decision_changes_nothing_and_reports_not_committed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    // Another replica's decision committed first.
    assert!(ar::resolve_row(&pool, f.view.id, "approved", "api").await.unwrap());
    let (r, done) = expiry("channel:chan-1");
    t.resolve.send(r).ok().unwrap();
    assert!(!done.await.unwrap());
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("approved", Some("api")));
    assert!(audit_rows(&pool).await.is_empty(), "the lost expiry wrote no audit row");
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
async fn an_expiry_whose_audit_write_fails_still_closes_the_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    break_audit(&pool).await;
    let (r, done) = expiry("channel:chan-1");
    t.resolve.send(r).ok().unwrap();
    assert!(!done.await.unwrap(), "no audit row, so not committed as a whole");
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("expired", Some("timeout")));
}

#[tokio::test]
async fn a_cancel_after_a_decision_made_elsewhere_changes_nothing_and_announces_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let mut events = tc.approvals().subscribe();
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc.clone());
    t.inserted.await.unwrap().unwrap();
    assert!(ar::resolve_row(&pool, f.view.id, "approved", "api").await.unwrap());
    // The gate is dropped after the decision committed: the cancel finds the row decided.
    drop(t.resolve);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), events.recv()).await.is_err(),
        "no `cancelled` is announced for a row this task did not change"
    );
    let got = row(&pool, f.view.id).await;
    assert_eq!((got.state.as_str(), got.resolution.as_deref()), ("approved", Some("api")));
}

/// The approval audit rows of this fixture's tool, `(reason, verdict, via, turn_id)`, once `n` exist (the row task writes after the
/// drop, so the read polls with a deadline).
async fn approval_audit_after_drop(pool: &PgPool, n: usize) -> Vec<(String, String, Option<String>, Option<String>)> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let got: Vec<(String, String, Option<String>, Option<String>)> =
                sqlx::query_as("SELECT reason, verdict, via, turn_id FROM authz_audit WHERE resource = $1 ORDER BY id")
                    .bind(format!("approval:{TOOL}"))
                    .fetch_all(pool)
                    .await
                    .unwrap();
            if got.len() >= n {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the audit row never arrived")
}

/// R8 fix wave I3: an `approved` row whose gate is dropped before it read the decision (the turn ended) never runs its tool. The row stays
/// `approved` (it records the decision); one `warn` and one `approved_not_run` audit row say what happened.
#[tokio::test]
async fn a_drop_that_finds_the_row_approved_records_approved_not_run_and_leaves_the_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    assert!(ar::resolve_row(&pool, f.view.id, "approved", "api").await.unwrap());
    drop(t.resolve);
    let got = approval_audit_after_drop(&pool, 1).await;
    // HA R10: the audit row names the surface that decided (here `api`), not always the channel.
    assert_eq!(got, vec![("approved_not_run".to_string(), "deny".to_string(), Some("api".to_string()), Some("turn-1".to_string()))]);
    let after = row(&pool, f.view.id).await;
    assert_eq!((after.state.as_str(), after.resolution.as_deref()), ("approved", Some("api")), "the row is not changed");
    // Nothing else is written afterwards.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(audit_rows(&pool).await.len(), 1, "exactly one approved_not_run row");
}

/// The gate that READ `approved` and let the call run marks it; its later drop of the row task records nothing.
#[tokio::test]
async fn a_gate_that_proceeded_records_nothing_when_it_drops_the_row_task() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    assert!(ar::resolve_row(&pool, f.view.id, "approved", "api").await.unwrap());
    t.proceeded.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(t.resolve);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(audit_rows(&pool).await.is_empty());
}

/// A row decided any other way needs no note: the call did not run, as recorded.
#[tokio::test]
async fn a_drop_that_finds_the_row_denied_records_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let f = fixture();
    let tc = Arc::new(TurnControl::default());
    let t = spawn_row_task(pool.clone(), f.new, f.view.clone(), TOOL.into(), tc);
    t.inserted.await.unwrap().unwrap();
    assert!(ar::resolve_row(&pool, f.view.id, "denied", "api").await.unwrap());
    drop(t.resolve);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(audit_rows(&pool).await.is_empty());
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

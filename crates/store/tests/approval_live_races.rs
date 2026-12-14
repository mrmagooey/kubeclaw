//! Forced races of `decide_live` (HA R8 task 2). Each race holds the approval row with an open `SELECT .. FOR UPDATE`, starts the two
//! sides one after the other (each seen waiting in `pg_locks` before the next starts), then releases the row: the first side queued
//! takes the row first, the second finds the outcome of the first. Nothing here depends on timing.

use std::future::Future;

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::approval_request::{
    self as ar, ApprovalAudit, Check, Decider, LiveDecision, LiveOutcome, NewApproval,
    ParkedDecision,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(8),
    )
    .await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    World { pool, _g: g, alice }
}

async fn live_row(w: &World, hash: Option<&str>) -> Uuid {
    let a = NewApproval {
        id: Uuid::new_v4(),
        principal: w.alice,
        turn_id: "turn-1".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: Some("to tell bob".into()),
        expires_at: Utc::now() + Dur::minutes(5),
        required_resources: None,
        channel_code_hash: hash.map(str::to_string),
        owner_subject: None,
    };
    ar::insert(&w.pool, &a).await.unwrap();
    a.id
}

/// Waits (deadline 10 s) until `n` lock requests of this database are not granted.
async fn wait_for_blocked(pool: &PgPool, n: i64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity s ON s.pid = l.pid \
             WHERE NOT l.granted AND s.datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= n {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fewer than {n} blocked lock requests"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Holds the row `id`, starts `first` and then `second` (each seen blocked), releases the row and returns both results.
async fn staged<A, B>(
    w: &World,
    id: Uuid,
    first: impl Future<Output = A> + Send + 'static,
    second: impl Future<Output = B> + Send + 'static,
) -> (A, B)
where
    A: Send + 'static,
    B: Send + 'static,
{
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let a = tokio::spawn(first);
    wait_for_blocked(&w.pool, 1).await;
    let b = tokio::spawn(second);
    wait_for_blocked(&w.pool, 2).await;
    hold.rollback().await.unwrap();
    (a.await.unwrap(), b.await.unwrap())
}

async fn api(pool: PgPool, id: Uuid, owner: Uuid, d: ParkedDecision) -> LiveOutcome {
    let decision = LiveDecision {
        id,
        decision: d,
        decider: Decider::Owner(owner),
        check: Check::Api { principal: owner },
        digest: Some(DIGEST),
        resolution: "api",
        via: "api",
        audit_reason: if d == ParkedDecision::Approve {
            "approved"
        } else {
            "denied"
        },
    };
    ar::decide_live(&pool, &decision).await.unwrap()
}

async fn code(pool: PgPool, id: Uuid, owner: Uuid, hash: &'static str) -> LiveOutcome {
    let decision = LiveDecision {
        id,
        decision: ParkedDecision::Approve,
        decider: Decider::Owner(owner),
        check: Check::Code {
            instance: "c1",
            conversation_ref: "room",
            principal: owner,
            subject: None,
            code_hash: hash,
        },
        digest: None,
        resolution: "channel",
        via: "channel:c1",
        audit_reason: "approved",
    };
    ar::decide_live(&pool, &decision).await.unwrap()
}

async fn expire(pool: PgPool, id: Uuid, owner: Uuid) -> bool {
    let audit = ApprovalAudit {
        principal: owner,
        qualified_tool: "mail__send",
        reason: "expired",
        turn_id: "turn-1",
        via: "channel:c1",
        rationale: None,
        agent_run: None,
    };
    ar::resolve_with_audit_by(&pool, id, "expired", "timeout", &audit, None, None)
        .await
        .unwrap()
}

async fn audit_reasons(w: &World) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

async fn resolved_events(w: &World, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM approval_event WHERE approval_id = $1 AND kind = 'resolved'",
    )
    .bind(id)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

fn state_of(o: &LiveOutcome) -> String {
    match o {
        LiveOutcome::NotPending { state } => state.clone(),
        other => panic!("expected NotPending, got {other:?}"),
    }
}

#[tokio::test]
async fn two_decisions_have_one_winner_one_audit_row_and_one_event() {
    for approve_first in [true, false] {
        let w = world().await;
        let id = live_row(&w, None).await;
        let (p1, p2) = (w.pool.clone(), w.pool.clone());
        let (first, second) = if approve_first {
            (ParkedDecision::Approve, ParkedDecision::Deny)
        } else {
            (ParkedDecision::Deny, ParkedDecision::Approve)
        };
        let (won, lost) = staged(
            &w,
            id,
            api(p1, id, w.alice, first),
            api(p2, id, w.alice, second),
        )
        .await;
        let winner = match won {
            LiveOutcome::Decided(r) => r.state,
            other => panic!("{other:?}"),
        };
        assert_eq!(winner, if approve_first { "approved" } else { "denied" });
        assert_eq!(
            state_of(&lost),
            winner,
            "the loser is told the winner's state"
        );
        assert_eq!(audit_reasons(&w).await, vec![winner]);
        assert_eq!(resolved_events(&w, id).await, 1);
    }
}

#[tokio::test]
async fn a_decision_and_the_owners_expiry_have_one_winner() {
    // Decision queued first: it wins, the expiry rolls back its audit row.
    let w = world().await;
    let id = live_row(&w, None).await;
    let (decision, expired) = staged(
        &w,
        id,
        api(w.pool.clone(), id, w.alice, ParkedDecision::Approve),
        expire(w.pool.clone(), id, w.alice),
    )
    .await;
    assert!(matches!(decision, LiveOutcome::Decided(_)));
    assert!(!expired);
    assert_eq!(audit_reasons(&w).await, vec!["approved"]);
    assert_eq!(resolved_events(&w, id).await, 1);
    // Expiry queued first: the decider sees `expired` and writes nothing.
    let w = world().await;
    let id = live_row(&w, None).await;
    let (expired, decision) = staged(
        &w,
        id,
        expire(w.pool.clone(), id, w.alice),
        api(w.pool.clone(), id, w.alice, ParkedDecision::Approve),
    )
    .await;
    assert!(expired);
    assert_eq!(state_of(&decision), "expired");
    assert_eq!(audit_reasons(&w).await, vec!["expired"]);
    assert_eq!(resolved_events(&w, id).await, 1);
}

async fn cancel(pool: PgPool) -> u64 {
    ar::cancel_pending_for_turn(&pool, "turn-1").await.unwrap()
}

#[tokio::test]
async fn a_decision_and_cancel_pending_for_turn_have_one_winner() {
    let w = world().await;
    let id = live_row(&w, None).await;
    let (decision, n) = staged(
        &w,
        id,
        api(w.pool.clone(), id, w.alice, ParkedDecision::Approve),
        cancel(w.pool.clone()),
    )
    .await;
    assert!(matches!(decision, LiveOutcome::Decided(_)));
    assert_eq!(n, 0, "the recovery gate's cancel finds nothing pending");
    assert_eq!(audit_reasons(&w).await, vec!["approved"]);
    assert_eq!(resolved_events(&w, id).await, 1);
    let w = world().await;
    let id = live_row(&w, None).await;
    let (n, decision) = staged(
        &w,
        id,
        cancel(w.pool.clone()),
        api(w.pool.clone(), id, w.alice, ParkedDecision::Approve),
    )
    .await;
    assert_eq!(n, 1);
    assert_eq!(state_of(&decision), "cancelled");
    assert!(audit_reasons(&w).await.is_empty());
    assert_eq!(resolved_events(&w, id).await, 1);
}

#[tokio::test]
async fn a_decision_after_a_cancel_by_recovery_is_refused_and_writes_nothing() {
    let w = world().await;
    let id = live_row(&w, Some("h")).await;
    assert_eq!(cancel(w.pool.clone()).await, 1);
    assert_eq!(
        state_of(&api(w.pool.clone(), id, w.alice, ParkedDecision::Approve).await),
        "cancelled"
    );
    assert!(matches!(
        code(w.pool.clone(), id, w.alice, "h").await,
        LiveOutcome::NotFound
    ));
    assert!(audit_reasons(&w).await.is_empty());
    assert_eq!(resolved_events(&w, id).await, 1, "only the cancel's event");
    let row = ar::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(
        (row.state.as_str(), row.resolution.as_deref()),
        ("cancelled", Some("coordinator_restart"))
    );
}

#[tokio::test]
async fn a_decision_racing_conversation_delete_has_one_winner() {
    // The erase scrubs the row's rationale and the audit rows that carry it. Whichever side takes the row first, the decision is made
    // once and the audit row it wrote never keeps the scrubbed rationale.
    for erase_first in [true, false] {
        let w = world().await;
        sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('c1', 'room')")
            .execute(&w.pool)
            .await
            .unwrap();
        let id = live_row(&w, None).await;
        let pool = w.pool.clone();
        let erase = async move {
            kubeclaw_store::conversation::erase(&pool, "c1", "room")
                .await
                .unwrap()
        };
        let decide = api(w.pool.clone(), id, w.alice, ParkedDecision::Approve);
        let (decision, erased) = if erase_first {
            let (e, d) = staged(&w, id, erase, decide).await;
            (d, e)
        } else {
            staged(&w, id, decide, erase).await
        };
        assert!(matches!(decision, LiveOutcome::Decided(_)));
        assert!(erased.is_some(), "the conversation existed");
        assert_eq!(audit_reasons(&w).await, vec!["approved"]);
        let rationale: Option<String> = sqlx::query_scalar(
            "SELECT rationale FROM authz_audit WHERE resource = 'approval:mail__send'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(rationale, None, "erase_first={erase_first}");
        assert_eq!(resolved_events(&w, id).await, 1);
    }
}

#[tokio::test]
async fn two_code_decisions_for_one_live_row_have_one_winner() {
    let w = world().await;
    let id = live_row(&w, Some("h")).await;
    let (won, lost) = staged(
        &w,
        id,
        code(w.pool.clone(), id, w.alice, "h"),
        code(w.pool.clone(), id, w.alice, "h"),
    )
    .await;
    assert!(matches!(won, LiveOutcome::Decided(_)));
    assert!(
        matches!(lost, LiveOutcome::NotFound),
        "a code decider is never told why: {lost:?}"
    );
    assert_eq!(audit_reasons(&w).await, vec!["approved"]);
    assert_eq!(resolved_events(&w, id).await, 1);
}

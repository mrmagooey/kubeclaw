//! Active-mode delivery row check (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7; HA R4 task 2): a task or group follow-up defers
//! when the conversation has a `running` turn row on another replica, and writes no audit row for it.
mod common;

use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::{task_tick_and_wait, task_tick_groups_and_wait};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::task::{self, TaskId};
use kubeclaw_store::task_group::{self, JoinOutcome};
use kubeclaw_store::turn::{insert_running, NewTurn, TurnKind};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);

struct D {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    conv: kubeclaw_store::conversation::ConversationId,
}

async fn world(active: bool) -> D {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let script = vec![vec![
        StreamEvent::TextDelta("reply".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]];
    let llm = Arc::new(FakeLlm::scripted(script));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink,
    );
    if active {
        deps.background = Arc::new(
            BackgroundJobs::new(BackgroundConfig::default())
                .with_instance_id(Uuid::new_v4())
                .with_singletons(Singletons::new(
                    LeaderGate::always(),
                    CoordinatorMode::Active,
                    Arc::new(NoProbe),
                )),
        );
    }
    D {
        pool,
        _g: g,
        principal: t.principal,
        deps: Arc::new(deps),
        llm,
        conv: t.conv,
    }
}

/// A `running` row of another owner for (chan-1, c1).
async fn foreign_running(d: &D) -> Uuid {
    let id = Uuid::new_v4();
    let row = NewTurn {
        id,
        kind: TurnKind::Inbound,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        principal_id: d.principal.0,
        conversation_id: Some(d.conv.0),
        source_ref: None,
        payload: None,
        owner: Uuid::new_v4(),
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut conn = d.pool.acquire().await.unwrap();
    insert_running(&mut conn, &row).await.unwrap();
    id
}

async fn end_foreign(d: &D, id: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(&d.pool)
    .await
    .unwrap();
}

async fn audit_count(d: &D) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&d.pool)
        .await
        .unwrap()
}

async fn make_due(d: &D, id: TaskId) {
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(id.0)
        .execute(&d.pool)
        .await
        .unwrap();
}

async fn make_group_due(d: &D, group: Uuid) {
    sqlx::query(
        "UPDATE task_group SET next_attempt_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(group)
    .execute(&d.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_task_delivery_defers_when_the_conversation_has_a_running_row_elsewhere_and_writes_no_audit(
) {
    let d = world(true).await;
    let row = completed_task(
        &d.pool,
        d.principal,
        "c1",
        "a",
        json!([{"type": "text", "text": "r"}]),
        false,
    )
    .await;
    let foreign = foreign_running(&d).await;
    let before = audit_count(&d).await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(row.id, DeliveryOutcome::Deferred)]);
    assert_eq!(
        audit_count(&d).await,
        before,
        "no authorization was attempted"
    );
    let r = task::get_task(&d.pool, row.id).await.unwrap().unwrap();
    assert_eq!(r.delivery_attempts, 1, "counted as a deferral");
    assert!(
        r.next_attempt_at.is_some_and(|t| t > chrono::Utc::now()),
        "the backoff is set"
    );
    assert_eq!(d.llm.requests().len(), 0);

    // The row ends; the next due attempt delivers.
    end_foreign(&d, foreign).await;
    make_due(&d, row.id).await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(row.id, DeliveryOutcome::Started)]);
}

#[tokio::test]
async fn single_mode_ignores_a_foreign_running_row_as_before() {
    let d = world(false).await;
    let row = completed_task(
        &d.pool,
        d.principal,
        "c1",
        "a",
        json!([{"type": "text", "text": "r"}]),
        false,
    )
    .await;
    foreign_running(&d).await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(row.id, DeliveryOutcome::Started)]);
}

async fn joined_group(d: &D) -> Uuid {
    let mut ids = Vec::new();
    for e in ["a", "b"] {
        ids.push(
            completed_task(
                &d.pool,
                d.principal,
                "c1",
                e,
                json!([{"type": "text", "text": e}]),
                false,
            )
            .await
            .id,
        );
    }
    match task_group::join_group(&d.pool, d.principal, "chan-1", "c1", d.conv, &ids, 3600)
        .await
        .unwrap()
    {
        JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_task_group_defers_when_the_conversation_has_a_running_row_elsewhere_and_writes_no_audit()
{
    let d = world(true).await;
    let g = joined_group(&d).await;
    let foreign = foreign_running(&d).await;
    let before = audit_count(&d).await;
    let (_, per_group) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Deferred)]);
    assert_eq!(audit_count(&d).await, before);
    let row = task_group::get_group(&d.pool, g).await.unwrap().unwrap();
    assert_eq!(row.delivery_attempts, 1);
    assert!(row.next_attempt_at.is_some_and(|t| t > chrono::Utc::now()));
    assert_eq!(d.llm.requests().len(), 0);

    end_foreign(&d, foreign).await;
    make_group_due(&d, g).await;
    let (_, per_group) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Started)]);
}

#[tokio::test]
async fn single_mode_group_ignores_a_foreign_running_row_as_before() {
    let d = world(false).await;
    let g = joined_group(&d).await;
    foreign_running(&d).await;
    let (_, per_group) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&d.deps))
        .await
        .unwrap();
    assert_eq!(per_group, vec![(g, DeliveryOutcome::Started)]);
}

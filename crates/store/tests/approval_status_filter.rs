//! The `status` filter of the approval list reads (HA R10 task 1): a stale pending row counts as expired, and `owners_of_approvals`.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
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
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    World { pool, _g: g, alice }
}

fn req(w: &World, turn_id: &str) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal: w.alice,
        turn_id: turn_id.into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: None,
        expires_at: Utc::now() + Dur::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

/// A fresh pending row, a stale pending row (past its deadline, not swept), an expired row and a denied row.
struct Rows {
    fresh: Uuid,
    stale: Uuid,
    expired: Uuid,
    denied: Uuid,
}

async fn rows(w: &World) -> Rows {
    let mut ids = Vec::new();
    for _ in 0..4 {
        let a = req(w, "turn-1");
        ar::insert(&w.pool, &a).await.unwrap();
        ids.push(a.id);
    }
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 minute' WHERE id = $1 OR id = $2")
        .bind(ids[1])
        .bind(ids[2])
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET state = 'expired', resolution = 'timeout', decided_at = now() WHERE id = $1")
        .bind(ids[2])
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api', decided_at = now() WHERE id = $1")
        .bind(ids[3])
        .execute(&w.pool)
        .await
        .unwrap();
    Rows {
        fresh: ids[0],
        stale: ids[1],
        expired: ids[2],
        denied: ids[3],
    }
}

async fn list(w: &World, state: Option<&str>) -> Vec<Uuid> {
    let mut v: Vec<Uuid> = ar::list_page(&w.pool, None, state, None, 50, true)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    v.sort();
    v
}

fn sorted(mut v: Vec<Uuid>) -> Vec<Uuid> {
    v.sort();
    v
}

#[tokio::test]
async fn expired_includes_a_stale_pending_row() {
    let w = world().await;
    let r = rows(&w).await;
    assert_eq!(
        list(&w, Some("expired")).await,
        sorted(vec![r.stale, r.expired])
    );
}

#[tokio::test]
async fn pending_excludes_a_stale_pending_row() {
    let w = world().await;
    let r = rows(&w).await;
    assert_eq!(list(&w, Some("pending")).await, vec![r.fresh]);
}

#[tokio::test]
async fn other_states_are_unchanged() {
    let w = world().await;
    let r = rows(&w).await;
    assert_eq!(list(&w, Some("denied")).await, vec![r.denied]);
    assert!(list(&w, Some("approved")).await.is_empty());
    assert_eq!(
        list(&w, None).await,
        sorted(vec![r.fresh, r.stale, r.expired, r.denied])
    );
}

#[tokio::test]
async fn list_page_for_applies_the_same_predicates() {
    let w = world().await;
    let r = rows(&w).await;
    let ids = |state: &'static str| {
        let pool = w.pool.clone();
        let who = [w.alice];
        async move {
            sorted(
                ar::list_page_for(&pool, &who, Some(state), None, 50, true)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|a| a.id)
                    .collect(),
            )
        }
    };
    assert_eq!(ids("expired").await, sorted(vec![r.stale, r.expired]));
    assert_eq!(ids("pending").await, vec![r.fresh]);
    assert_eq!(ids("denied").await, vec![r.denied]);
}

async fn insert_turn(w: &World, id: Uuid, kind: &str, owner: Uuid) {
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1, $2, 'c1', $3, $4, 'running', $5, now() + interval '1 minute')",
    )
    .bind(id)
    .bind(kind)
    .bind(format!("room-{id}"))
    .bind(w.alice)
    .bind(owner)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn owners_of_approvals_matches_owner_of_approval_for_turn_and_run_attributed_rows() {
    use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
    let w = world().await;
    let (turn_owner, run_owner, maint_owner) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let turn = Uuid::new_v4();
    insert_turn(&w, turn, "inbound", turn_owner).await;
    let maint = Uuid::new_v4();
    insert_turn(&w, maint, "maintenance", maint_owner).await;
    let by_turn = req(&w, &turn.to_string());
    let by_maint = req(&w, &maint.to_string());
    let by_run = req(&w, "turn-1");
    let unattributed = req(&w, "not-a-uuid");
    for a in [&by_turn, &by_maint, &by_run, &unattributed] {
        ar::insert(&w.pool, a).await.unwrap();
    }
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, "c1", "room")
        .await
        .unwrap()
        .0;
    let run = NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "background".into(),
        principal: w.alice,
        conversation_id: conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    };
    let run_id = agent_run::insert(
        &w.pool,
        &run,
        run_owner,
        std::time::Duration::from_secs(60),
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET agent_run_id = $2 WHERE id = $1")
        .bind(by_run.id)
        .bind(run_id)
        .execute(&w.pool)
        .await
        .unwrap();
    let all = [
        by_turn.id,
        by_maint.id,
        by_run.id,
        unattributed.id,
        Uuid::new_v4(),
    ];
    let mut expected = Vec::new();
    for id in all {
        if let Some(o) = ar::owner_of_approval(&w.pool, id).await.unwrap() {
            expected.push((id, o));
        }
    }
    expected.sort();
    assert_eq!(expected.len(), 2, "turn and run attributed only");
    let mut got = ar::owners_of_approvals(&w.pool, &all).await.unwrap();
    got.sort();
    assert_eq!(got, expected);
    assert!(ar::owners_of_approvals(&w.pool, &[])
        .await
        .unwrap()
        .is_empty());
}

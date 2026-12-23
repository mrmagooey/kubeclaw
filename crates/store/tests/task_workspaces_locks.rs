//! Lock order of the erase paths against the warm reap and a starting pod: a `warm_sandbox` row is always locked or updated before
//! a `managed_volume` row (docs/specs/2026-12-23-v2-task-workspaces.md section 8). Real concurrency, no mocks.

use kubeclaw_store::volume::{self as vol, Caps as VolCaps, VolumeClass};
use kubeclaw_store::warm_sandbox::{self as warm, Caps, Holds, NewWarm};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::future::Future;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const LIFE: Duration = Duration::from_secs(3600);
const CAPS: Caps = Caps {
    per_principal: 50,
    task_per_principal: 50,
    total: 500,
};
const VOL_CAPS: VolCaps = VolCaps {
    per_principal: 100,
    principal_mib: 1_000_000,
    total: 1000,
};
const ROUNDS: usize = 25;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
    me: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    vol::put_class(
        &pool,
        &VolumeClass {
            name: "scratch".into(),
            scope: "task".into(),
            size_mib: Some(64),
            storage_class: None,
            idle_days: None,
            claim: None,
            description: String::new(),
            retain_seconds: 0,
        },
    )
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
        me: Uuid::new_v4(),
    }
}

async fn running_task(w: &World) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'ref', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

/// A provisioned task volume leased to `owner`.
async fn leased_volume(w: &World, task: Uuid, owner: Uuid) -> vol::VolumeRow {
    let row = vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        "scratch",
        w.user,
        Some(w.conv),
        Some(task),
        VOL_CAPS,
        owner,
        LEASE,
    )
    .await
    .unwrap();
    assert!(vol::mark_provisioned(&w.pool, row.id, owner).await.unwrap());
    row
}

async fn start_holding(
    w: &World,
    task: Uuid,
    volumes: &[Uuid],
    owner: Uuid,
) -> Result<warm::WarmRow, warm::StartError> {
    let id = Uuid::new_v4();
    let pod = format!("warm-{id}");
    warm::start_row_with_holds(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal: w.user,
            conversation_id: w.conv,
            task_id: Some(task),
            pod_name: &pod,
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        CAPS,
        w.me,
        LEASE,
        &Holds { volumes, owner },
    )
    .await
}

async fn bounded<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .expect("deadlocked or stuck for 30 s")
}

/// No volume names a warm row that does not exist.
async fn dangling_holds(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM managed_volume v WHERE v.holder_warm_id IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM warm_sandbox s WHERE s.id = v.holder_warm_id)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

/// Every `erasing` volume has no holder or a holder that is `stopping`.
async fn erasing_with_live_holder(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM managed_volume v WHERE v.state = 'erasing' AND v.holder_warm_id IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM warm_sandbox s WHERE s.id = v.holder_warm_id AND s.state = 'stopping')",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn mark_class_erasing_against_the_reap_neither_deadlocks_nor_leaks_a_hold() {
    let w = world().await;
    let t = running_task(&w).await;
    bounded(async {
        for _ in 0..ROUNDS {
            let v = leased_volume(&w, t, w.me).await;
            let row = start_holding(&w, t, &[v.id], w.me).await.unwrap();
            assert!(warm::mark_stopping(&w.pool, row.id, "task_ended")
                .await
                .unwrap());
            let (erased, deleted) = tokio::join!(
                vol::mark_class_erasing(&w.pool, "scratch", "operator"),
                warm::delete_row(&w.pool, row.id)
            );
            erased.expect("mark_class_erasing failed (deadlock?)");
            assert!(deleted.expect("delete_row failed (deadlock?)"));
            assert_eq!(dangling_holds(&w).await, 0);
            // Rows left over from this round are erasing; clear them so the next round starts clean.
            for r in vol::erasing_rows(&w.pool).await.unwrap() {
                vol::delete_row(&w.pool, r.id).await.unwrap();
            }
        }
    })
    .await;
}

#[tokio::test]
async fn a_conversion_in_the_erase_window_never_leaves_an_erasing_volume_with_a_live_holder() {
    let w = world().await;
    let t = running_task(&w).await;
    bounded(async {
        for _ in 0..ROUNDS {
            let v = leased_volume(&w, t, w.me).await;
            let ids = [v.id];
            let (erased, started) = tokio::join!(
                vol::mark_class_erasing(&w.pool, "scratch", "operator"),
                start_holding(&w, t, &ids, w.me)
            );
            erased.expect("mark_class_erasing failed (deadlock?)");
            // The start either won the volume (and was then stopped) or found it erasing/busy.
            if let Err(e) = started {
                assert!(
                    matches!(e, warm::StartError::VolumeBusy(_) | warm::StartError::Busy),
                    "unexpected start error: {e}"
                );
            }
            assert_eq!(erasing_with_live_holder(&w).await, 0);
            // Reap whatever stopped, then clear the erased rows for the next round.
            for r in warm::stopping_rows(&w.pool).await.unwrap() {
                warm::delete_row(&w.pool, r.id).await.unwrap();
            }
            for r in vol::erasing_rows(&w.pool).await.unwrap() {
                vol::delete_row(&w.pool, r.id).await.unwrap();
            }
            sqlx::query("DELETE FROM warm_sandbox")
                .execute(&w.pool)
                .await
                .unwrap();
        }
    })
    .await;
}

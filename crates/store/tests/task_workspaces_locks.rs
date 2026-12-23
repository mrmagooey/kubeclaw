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
    let mut start_won = 0;
    bounded(async {
        for _ in 0..ROUNDS {
            let v = leased_volume(&w, t, w.me).await;
            let ids = [v.id];
            let (started, erased) = tokio::join!(
                start_holding(&w, t, &ids, w.me),
                vol::mark_class_erasing(&w.pool, "scratch", "operator")
            );
            erased.expect("mark_class_erasing failed (deadlock?)");
            // The start either won the volume (and was then stopped) or found it erasing/busy.
            match started {
                Ok(_) => start_won += 1,
                Err(e) => assert!(
                    matches!(e, warm::StartError::VolumeBusy(_) | warm::StartError::Busy),
                    "unexpected start error: {e}"
                ),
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
    // The start is polled first, so it must win some rounds (and then be stopped by the erase); a run where it never wins would
    // not have exercised the conversion-in-the-window case at all. The deterministic versions follow.
    assert!(start_won >= 1, "the start never won a round");
}

// ---------- deterministic interleave: a hold appears between the holder read and the volume update ----------

/// Waits until some statement of this database is blocked on a lock.
async fn wait_for_lock_wait(w: &World) {
    for _ in 0..200 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no statement ever blocked on a lock");
}

/// On transaction `tx` (connection B): a `ready` warm row of the task, then the volume held by it. Owner and lease stay NULL (the CHECK
/// shape of a hold).
async fn hold_on(tx: &mut sqlx::PgConnection, w: &World, task: Uuid, volume: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, task_id, generation) VALUES ('box', $1, $2, $3, 1) \
         ON CONFLICT DO NOTHING",
    )
    .bind(w.user)
    .bind(w.conv)
    .bind(task)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, pod_name, fingerprint, state, expires_at, generation, task_id) \
         VALUES ($1, 'box', $2, $3, $4, 'fp1', 'ready', now() + interval '1 hour', 1, $5)",
    )
    .bind(id)
    .bind(w.user)
    .bind(w.conv)
    .bind(format!("warm-{id}"))
    .bind(task)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE managed_volume SET holder_warm_id = $2, owner_instance = NULL, lease_until = NULL WHERE id = $1",
    )
    .bind(volume)
    .bind(id)
    .execute(&mut *tx)
    .await
    .unwrap();
    id
}

/// A provisioned, un-held, `busy` task volume (the per-call lease of a pod that is about to start).
async fn busy_volume(w: &World, task: Uuid) -> vol::VolumeRow {
    leased_volume(w, task, w.me).await
}

async fn warm_state(w: &World, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, stop_reason FROM warm_sandbox WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_hold_taken_between_the_read_and_the_update_is_stopped_on_the_retry() {
    let w = world().await;
    let t = running_task(&w).await;
    let v = busy_volume(&w, t).await;
    bounded(async {
        let mut b = w.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM managed_volume WHERE id = $1 FOR UPDATE")
            .bind(v.id)
            .fetch_all(&mut *b)
            .await
            .unwrap();
        let pool = w.pool.clone();
        let erase = tokio::spawn(async move { vol::mark_erasing(&pool, v.id, "operator").await });
        wait_for_lock_wait(&w).await;
        let holder = hold_on(&mut b, &w, t, v.id).await;
        b.commit().await.unwrap();

        assert!(erase.await.unwrap().expect("the retry must succeed"));
        assert_eq!(
            warm_state(&w, holder).await,
            ("stopping".into(), Some("volume_erased".into()))
        );
        let after = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
        assert_eq!(after.state, "erasing");
        assert_eq!(after.holder_warm_id, Some(holder));
    })
    .await;
}

#[tokio::test]
async fn the_same_race_inside_a_callers_transaction_rolls_back_to_a_savepoint_and_retries() {
    let w = world().await;
    let t = running_task(&w).await;
    let v = busy_volume(&w, t).await;
    bounded(async {
        let mut b = w.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM managed_volume WHERE id = $1 FOR UPDATE")
            .bind(v.id)
            .fetch_all(&mut *b)
            .await
            .unwrap();
        let pool = w.pool.clone();
        let conv = w.conv;
        let erase = tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            // Work of the caller before the erase stays in its transaction across the savepoint rollback.
            sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
            let pvcs = vol::erase_conversation(&mut tx, conv).await?;
            tx.commit().await?;
            anyhow::Ok(pvcs)
        });
        wait_for_lock_wait(&w).await;
        let holder = hold_on(&mut b, &w, t, v.id).await;
        b.commit().await.unwrap();

        let pvcs = erase.await.unwrap().expect("the retry must succeed");
        assert_eq!(pvcs, vec![v.pvc_name.clone()]);
        assert_eq!(
            warm_state(&w, holder).await,
            ("stopping".into(), Some("erased".into()))
        );
        let after = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
        assert_eq!(
            (after.state.as_str(), after.holder_warm_id),
            ("erasing", Some(holder))
        );
    })
    .await;
}

#[tokio::test]
async fn a_lost_race_with_no_attempts_left_is_holder_race_and_changes_nothing() {
    let w = world().await;
    let t = running_task(&w).await;
    let v = busy_volume(&w, t).await;
    bounded(async {
        let mut b = w.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM managed_volume WHERE id = $1 FOR UPDATE")
            .bind(v.id)
            .fetch_all(&mut *b)
            .await
            .unwrap();
        let pool = w.pool.clone();
        let erase =
            tokio::spawn(
                async move { vol::mark_erasing_attempts(&pool, v.id, "operator", 1).await },
            );
        wait_for_lock_wait(&w).await;
        let holder = hold_on(&mut b, &w, t, v.id).await;
        b.commit().await.unwrap();

        let err = erase
            .await
            .unwrap()
            .expect_err("one attempt cannot win the race");
        assert!(err.downcast_ref::<vol::HolderRace>().is_some(), "{err:#}");
        let after = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
        assert_eq!(
            (after.state.as_str(), after.holder_warm_id),
            ("busy", Some(holder))
        );
        assert_eq!(warm_state(&w, holder).await.0, "ready");
    })
    .await;
}

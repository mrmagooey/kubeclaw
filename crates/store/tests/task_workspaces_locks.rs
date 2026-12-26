//! Lock order of the erase paths against the warm reap and a starting pod: a `warm_sandbox` row is always locked or updated before
//! a `managed_volume` row (docs/specs/2026-12-23-v2-task-workspaces.md section 8). Real concurrency, no mocks.

use kubeclaw_store::task;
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
            let (started, erased) = tokio::join!(
                start_holding(&w, t, &ids, w.me),
                vol::mark_class_erasing(&w.pool, "scratch", "operator")
            );
            erased.expect("mark_class_erasing failed (deadlock?)");
            // The start either won the volume (and was then stopped) or found it erasing/busy.
            match started {
                Ok(_) => {}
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
    // Which side wins a round varies; the deterministic interleaves below pin each outcome.
}

// ---------- deterministic interleave: a hold appears between the holder read and the volume update ----------

/// Waits until some statement of this database is blocked on a lock.
async fn wait_for_lock_wait(w: &World) {
    wait_for_lock_waits(w, 1).await
}

/// Waits until at least `n` statements of this database are blocked on a lock.
async fn wait_for_lock_waits(w: &World, n: i64) {
    for _ in 0..200 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        if waiting >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("fewer than {n} statements ever blocked on a lock");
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

// ---------- start_row against every task-ending path ----------

#[derive(Clone, Copy, Debug)]
enum Ender {
    Complete,
    Cancel,
    Timeout,
    ParentCancelled,
    ConversationDeleted,
}

/// A fresh conversation of the world's user.
async fn new_conversation(w: &World) -> Uuid {
    let conv = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)",
    )
    .bind(conv)
    .execute(&w.pool)
    .await
    .unwrap();
    conv
}

/// A running capability task (`external_id` returned) in `conv`.
async fn capability_task(w: &World, conv: Uuid) -> (Uuid, String) {
    let ext = format!("ext-{}", Uuid::new_v4());
    let conv_ref = conv.to_string();
    let nt = task::NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: &ext,
        principal: kubeclaw_store::PrincipalId(w.user),
        channel_instance: "c1",
        conversation_ref: &conv_ref,
        conversation_id: conv,
        origin_turn_id: "turn-1",
        description: "scan",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    match task::create_task(&w.pool, &nt).await.unwrap() {
        task::CreateOutcome::Created(r) => (r.id.0, ext),
        other => panic!("expected Created, got {other:?}"),
    }
}

/// A running `agent` child of `parent`.
async fn child_of(w: &World, conv: Uuid, parent: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
            conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', $4, $5, 'turn-1', 'child', now() + interval '1 hour', $6)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(conv.to_string())
    .bind(conv)
    .bind(parent)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

/// One iteration: the task a warm row is scoped to, and the future-to-be that ends it.
async fn run_ender(w: &World, kind: Ender, conv: Uuid, ext: &str, ended: Uuid, parent: Uuid) {
    let me = kubeclaw_store::PrincipalId(w.user);
    match kind {
        Ender::Complete => {
            task::complete_task(
                &w.pool,
                "capability",
                "echo",
                ext,
                &serde_json::json!([]),
                false,
                task::ResultFiltered::None,
            )
            .await
            .expect("complete_task failed (deadlock?)");
        }
        Ender::Cancel | Ender::ParentCancelled => {
            let id = if matches!(kind, Ender::Cancel) {
                ended
            } else {
                parent
            };
            task::cancel_task_as(&w.pool, task::TaskId(id), me, "admin")
                .await
                .expect("cancel_task_as failed (deadlock?)");
        }
        Ender::Timeout => {
            task::timeout_overdue(&w.pool, 50)
                .await
                .expect("timeout_overdue failed (deadlock?)");
        }
        Ender::ConversationDeleted => {
            sqlx::query("DELETE FROM conversation WHERE id = $1")
                .bind(conv)
                .execute(&w.pool)
                .await
                .expect("conversation delete failed (deadlock?)");
        }
    }
}

/// A randomised smoke test: the ender is staggered, so which side wins varies and most runs have the start ahead. The deterministic
/// end-first and start-first interleaves follow it.
#[tokio::test]
async fn start_row_runs_against_every_task_ending_path_without_a_deadlock() {
    let w = world().await;
    bounded(async {
        for kind in [
            Ender::Complete,
            Ender::Cancel,
            Ender::Timeout,
            Ender::ParentCancelled,
            Ender::ConversationDeleted,
        ] {
            let mut started = 0;
            for i in 0..30u64 {
                let conv = new_conversation(&w).await;
                let (parent, ext) = capability_task(&w, conv).await;
                // The warm row belongs to the child for the parent-cancel case, otherwise to the task itself.
                let scope = if matches!(kind, Ender::ParentCancelled) {
                    child_of(&w, conv, parent).await
                } else {
                    parent
                };
                if matches!(kind, Ender::Timeout) {
                    sqlx::query(
                        "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1",
                    )
                    .bind(parent)
                    .execute(&w.pool)
                    .await
                    .unwrap();
                }
                let owner = Uuid::new_v4();
                let v = vol::create_instance(
                    &w.pool,
                    Uuid::new_v4(),
                    "scratch",
                    w.user,
                    Some(conv),
                    Some(scope),
                    VOL_CAPS,
                    owner,
                    LEASE,
                )
                .await
                .unwrap();
                assert!(vol::mark_provisioned(&w.pool, v.id, owner).await.unwrap());
                let id = Uuid::new_v4();
                let pod = format!("warm-{id}");
                let ids = [v.id];
                let new_warm = NewWarm {
                    id,
                    sandbox: "box",
                    principal: w.user,
                    conversation_id: conv,
                    task_id: Some(scope),
                    pod_name: &pod,
                    fingerprint: "fp1",
                    lifetime: LIFE,
                };
                let holds = Holds {
                    volumes: &ids,
                    owner,
                };
                let start =
                    warm::start_row_with_holds(&w.pool, &new_warm, CAPS, w.me, LEASE, &holds);
                let (res, ()) = tokio::join!(start, async {
                    // Staggered, so the ender lands at every point of the start.
                    tokio::time::sleep(Duration::from_micros(i * 120)).await;
                    run_ender(&w, kind, conv, &ext, scope, parent).await
                });
                let rows: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM warm_sandbox WHERE id = $1")
                        .bind(id)
                        .fetch_one(&w.pool)
                        .await
                        .unwrap();
                let held: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM managed_volume WHERE holder_warm_id IS NOT NULL",
                )
                .fetch_one(&w.pool)
                .await
                .unwrap();
                match res {
                    Ok(_) => {
                        started += 1;
                        assert_eq!(rows, 1, "{kind:?}: a won start has its row");
                    }
                    Err(warm::StartError::TaskEnded | warm::StartError::Gone) => {
                        assert_eq!(
                            (rows, held),
                            (0, 0),
                            "{kind:?}: a refused start leaves no row and no hold"
                        );
                    }
                    Err(e) => panic!("{kind:?}: unexpected start outcome: {e}"),
                }
                for table in ["warm_sandbox", "managed_volume"] {
                    sqlx::query(&format!("DELETE FROM {table}"))
                        .execute(&w.pool)
                        .await
                        .unwrap();
                }
            }
            eprintln!("{kind:?}: {started} of 30 starts won the race");
        }
    })
    .await;
}

/// End-first: the task end holds the task row while the start waits for its SHARE lock; once the end commits the start is refused
/// and leaves no warm row and no hold.
#[tokio::test]
async fn a_start_that_waits_for_the_task_row_while_the_task_ends_is_refused_and_leaves_nothing() {
    let w = world().await;
    let t = running_task(&w).await;
    let v = leased_volume(&w, t, w.me).await;
    bounded(async {
        let mut b = w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
            .bind(t)
            .fetch_all(&mut *b)
            .await
            .unwrap();
        let pool = w.pool.clone();
        let (user, conv, me) = (w.user, w.conv, w.me);
        let start = tokio::spawn(async move {
            let id = Uuid::new_v4();
            let pod = format!("warm-{id}");
            let ids = [v.id];
            warm::start_row_with_holds(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: user,
                    conversation_id: conv,
                    task_id: Some(t),
                    pod_name: &pod,
                    fingerprint: "fp1",
                    lifetime: LIFE,
                },
                CAPS,
                me,
                LEASE,
                &Holds {
                    volumes: &ids,
                    owner: me,
                },
            )
            .await
        });
        wait_for_lock_wait(&w).await;
        sqlx::query(
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1",
        )
        .bind(t)
        .execute(&mut *b)
        .await
        .unwrap();
        b.commit().await.unwrap();

        let err = start.await.unwrap().expect_err("the task ended first");
        assert!(matches!(err, warm::StartError::TaskEnded), "{err}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM warm_sandbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        let after = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
        assert_eq!(after.holder_warm_id, None);
        assert_eq!(after.owner_instance, Some(w.me));
    })
    .await;
}

/// Start-first: the start holds the task SHARE lock (blocked on the volume row, after the warm insert) while the task end waits
/// for the task row; both finish once the volume row is free, and the task-end sweep then stops the row with its hold intact.
#[tokio::test]
async fn a_task_end_that_waits_for_a_starting_pod_lets_the_start_finish_and_the_sweep_stop_it() {
    let w = world().await;
    let t = running_task(&w).await;
    let v = leased_volume(&w, t, w.me).await;
    bounded(async {
        let mut b = w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM managed_volume WHERE id = $1 FOR UPDATE")
            .bind(v.id)
            .fetch_all(&mut *b)
            .await
            .unwrap();
        let pool = w.pool.clone();
        let (user, conv, me) = (w.user, w.conv, w.me);
        let start = tokio::spawn(async move {
            let id = Uuid::new_v4();
            let pod = format!("warm-{id}");
            let ids = [v.id];
            warm::start_row_with_holds(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: user,
                    conversation_id: conv,
                    task_id: Some(t),
                    pod_name: &pod,
                    fingerprint: "fp1",
                    lifetime: LIFE,
                },
                CAPS,
                me,
                LEASE,
                &Holds {
                    volumes: &ids,
                    owner: me,
                },
            )
            .await
        });
        wait_for_lock_waits(&w, 1).await;
        let pool = w.pool.clone();
        let ender = tokio::spawn(async move {
            task::cancel_task_as(
                &pool,
                task::TaskId(t),
                kubeclaw_store::PrincipalId(user),
                "admin",
            )
            .await
        });
        wait_for_lock_waits(&w, 2).await;
        b.commit().await.unwrap();

        let row = start.await.unwrap().expect("the start was first");
        ender
            .await
            .unwrap()
            .expect("the end completes after the start");
        // The pod is up (ready), so the lease exclusion no longer applies.
        assert!(warm::mark_busy(&w.pool, row.id, w.me, LEASE).await.unwrap());
        assert!(warm::release(&w.pool, row.id, w.me, None).await.unwrap());
        let stopped = warm::stop_task_ended(&w.pool).await.unwrap();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].id, row.id);
        assert_eq!(
            warm_state(&w, row.id).await,
            ("stopping".into(), Some("task_ended".into()))
        );
        let held = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
        assert_eq!(
            (held.state.as_str(), held.holder_warm_id),
            ("busy", Some(row.id))
        );
    })
    .await;
}

//! `task.supervisor_instance` (HA-D7): compare-and-set claim, listing of foreign supervisors, and the insert.
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

async fn world() -> (PgPool, kubeclaw_test_support::Guard, PrincipalId) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    (pool, g, principal)
}

async fn job(pool: &PgPool, principal: PrincipalId, supervisor: Option<Uuid>) -> TaskId {
    let conv = load_or_create_conversation(pool, "chan-1", "c1")
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let ext = task::job_external_id(id);
    let new = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "job",
        id: Some(id),
        global_cap: Some(1000),
        capability: "slow",
        external_id: &ext,
        principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: conv.0,
        origin_turn_id: "turn-0",
        description: "background tool slow",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    let out = match supervisor {
        Some(_) => task::create_task_supervised(pool, &new, None, supervisor)
            .await
            .unwrap(),
        None => task::create_task(pool, &new).await.unwrap(),
    };
    match out {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

async fn supervisor_of(pool: &PgPool, id: TaskId) -> Option<Uuid> {
    sqlx::query_scalar("SELECT supervisor_instance FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn claim_job_supervision_is_a_compare_and_set_on_the_seen_value() {
    let (pool, _g, p) = world().await;
    let (a, b, old) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    // A NULL seen matches a NULL column; the second claimant with the same seen loses.
    let id = job(&pool, p, None).await;
    assert!(task::claim_job_supervision(&pool, id, None, a)
        .await
        .unwrap());
    assert!(!task::claim_job_supervision(&pool, id, None, b)
        .await
        .unwrap());
    assert_eq!(supervisor_of(&pool, id).await, Some(a));
    // A concrete seen value.
    let id2 = job(&pool, p, Some(old)).await;
    assert!(!task::claim_job_supervision(&pool, id2, Some(a), b)
        .await
        .unwrap());
    let (r1, r2) = tokio::join!(
        task::claim_job_supervision(&pool, id2, Some(old), a),
        task::claim_job_supervision(&pool, id2, Some(old), b)
    );
    assert_eq!([r1.unwrap(), r2.unwrap()].iter().filter(|w| **w).count(), 1);
    // A terminal row is never claimed.
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'x' WHERE id = $1")
        .bind(id.0)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!task::claim_job_supervision(&pool, id, Some(a), b)
        .await
        .unwrap());
}

#[tokio::test]
async fn foreign_supervisors_lists_each_job_supervisor_once_with_its_liveness() {
    let (pool, _g, p) = world().await;
    let (me, live, gone, aged) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    for s in [me, live, live, gone, aged] {
        job(&pool, p, Some(s)).await;
    }
    job(&pool, p, None).await;
    for id in [live, aged] {
        sqlx::query(
            "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
             VALUES ($1, 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 1, 'single')",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(aged)
        .execute(&pool)
        .await
        .unwrap();
    let mut got = task::foreign_supervisors(&pool, me).await.unwrap();
    got.sort_by_key(|o| o.owner);
    let mut want = vec![
        (live, true, false),
        (gone, false, false),
        (aged, false, true),
    ];
    want.sort_by_key(|w| w.0);
    let got: Vec<_> = got
        .into_iter()
        .map(|o| (o.owner, o.row_alive, o.heartbeat_aged))
        .collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn create_task_supervised_stores_the_supervisor_and_create_task_stores_null() {
    let (pool, _g, p) = world().await;
    let s = Uuid::new_v4();
    let with = job(&pool, p, Some(s)).await;
    let without = job(&pool, p, None).await;
    assert_eq!(supervisor_of(&pool, with).await, Some(s));
    assert_eq!(supervisor_of(&pool, without).await, None);
    let rows = task::running_job_rows_supervised(&pool, Uuid::new_v4(), &[], true, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|r| r.row.id == with && r.supervisor == Some(s)));
    assert!(rows
        .iter()
        .any(|r| r.row.id == without && r.supervisor.is_none()));
}

async fn register_alive(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
         VALUES ($1, 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 1, 'single')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_batch_of_live_peer_rows_does_not_hide_a_dead_peers_or_unsupervised_row() {
    let (pool, _g, p) = world().await;
    let me = Uuid::new_v4();
    let live = Uuid::new_v4();
    let dead = Uuid::new_v4();
    register_alive(&pool, live).await;
    // Oldest first: a batch-sized run of the live peer's rows comes before everything else.
    for _ in 0..3 {
        job(&pool, p, Some(live)).await;
    }
    let dead_row = job(&pool, p, Some(dead)).await;
    let null_row = job(&pool, p, None).await;
    let own_row = job(&pool, p, Some(me)).await;
    let rows = task::running_job_rows_supervised(&pool, me, &[], true, 3)
        .await
        .unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.row.id).collect();
    assert_eq!(ids, vec![dead_row, null_row, own_row]);
    // A live-looking peer the caller found dead (its lock is free) is visible again.
    let looks_alive_dead = job(&pool, p, Some(live)).await;
    let rows = task::running_job_rows_supervised(&pool, me, &[live], true, 10)
        .await
        .unwrap();
    assert!(rows.iter().any(|r| r.row.id == looks_alive_dead));
    end_row(&pool, looks_alive_dead).await;
    // The same filter serves the reaper.
    for id in [dead_row, null_row, own_row] {
        end_row(&pool, id).await;
    }
    let live_row = job(&pool, p, Some(live)).await;
    end_row(&pool, live_row).await;
    let reap = task::unreaped_job_rows_supervised(&pool, me, &[], true, 10)
        .await
        .unwrap();
    let mut got: Vec<_> = reap.iter().map(|r| r.row.id.0).collect();
    got.sort();
    let mut want = vec![dead_row.0, null_row.0, own_row.0];
    want.sort();
    assert_eq!(got, want);
}

#[tokio::test]
async fn a_non_leader_sees_only_its_own_rows_even_behind_a_batch_of_foreign_dead_ones() {
    let (pool, _g, p) = world().await;
    let me = Uuid::new_v4();
    let dead = Uuid::new_v4();
    for _ in 0..3 {
        job(&pool, p, Some(dead)).await;
    }
    job(&pool, p, None).await;
    let own_row = job(&pool, p, Some(me)).await;
    let rows = task::running_job_rows_supervised(&pool, me, &[], false, 3)
        .await
        .unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.row.id).collect();
    assert_eq!(ids, vec![own_row]);
    end_row(&pool, own_row).await;
    let reap = task::unreaped_job_rows_supervised(&pool, me, &[], false, 3)
        .await
        .unwrap();
    assert_eq!(reap.len(), 1);
    assert_eq!(reap[0].row.id, own_row);
}

async fn end_row(pool: &PgPool, id: TaskId) {
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'x' WHERE id = $1")
        .bind(id.0)
        .execute(pool)
        .await
        .unwrap();
}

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
    let rows = task::running_job_rows_supervised(&pool, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|r| r.row.id == with && r.supervisor == Some(s)));
    assert!(rows
        .iter()
        .any(|r| r.row.id == without && r.supervisor.is_none()));
}

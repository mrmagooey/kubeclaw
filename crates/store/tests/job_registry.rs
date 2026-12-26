//! Migration 0127 and the live-Job registry functions of `egress_workload`.
use kubeclaw_store::egress::{
    end_jobs, job_liveness, live_rows_older_than, record_pod, register_live_workload, JobLiveness,
    RegisterOutcome, Workload, MAX_END_BATCH,
};
use kubeclaw_store::retention::prune_egress_workloads_batch;
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use std::net::IpAddr;
use std::time::Duration;
use uuid::Uuid;

async fn user(pool: &PgPool) -> Uuid {
    insert_user(
        pool,
        &format!("u{}", Uuid::new_v4().simple()),
        None,
        "active",
    )
    .await
}

fn wl(job: Uuid, principal: Uuid) -> Workload {
    Workload {
        job_id: job,
        principal,
        turn_id: Some("t".into()),
        call_id: None,
        tool: None,
        task_id: None,
        agent_run_id: None,
    }
}

async fn live(pool: &PgPool) -> Uuid {
    let u = user(pool).await;
    let job = Uuid::new_v4();
    assert_eq!(
        register_live_workload(pool, &wl(job, u)).await.unwrap(),
        RegisterOutcome::Live
    );
    job
}

async fn ended_at(pool: &PgPool, job: Uuid) -> Option<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar("SELECT ended_at FROM egress_workload WHERE job_id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0127_adds_three_columns_and_the_partial_index() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let cols: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
         WHERE table_name = 'egress_workload' AND column_name IN ('ended_at', 'pod_ip', 'pod_uid') ORDER BY column_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        cols,
        vec![
            (
                "ended_at".into(),
                "timestamp with time zone".into(),
                "YES".into()
            ),
            ("pod_ip".into(), "inet".into(), "YES".into()),
            ("pod_uid".into(), "text".into(), "YES".into()),
        ]
    );
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'egress_workload_live_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        def.contains("(created_at)") && def.contains("WHERE (ended_at IS NULL)"),
        "{def}"
    );
}

#[tokio::test]
async fn end_is_idempotent_and_write_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let job = live(&pool).await;
    assert_eq!(end_jobs(&pool, &[job]).await.unwrap(), 1);
    let first = ended_at(&pool, job).await.expect("ended");
    sqlx::query(
        "UPDATE egress_workload SET ended_at = ended_at - interval '1 hour' WHERE job_id = $1",
    )
    .bind(job)
    .execute(&pool)
    .await
    .unwrap();
    let backdated = ended_at(&pool, job).await.unwrap();
    assert!(backdated < first);
    assert_eq!(
        end_jobs(&pool, &[job, Uuid::new_v4()]).await.unwrap(),
        0,
        "an ended or unknown id changes nothing"
    );
    assert_eq!(
        ended_at(&pool, job).await,
        Some(backdated),
        "the first end time stays"
    );
}

#[tokio::test]
async fn pod_ip_is_write_once_and_not_written_on_an_ended_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let job = live(&pool).await;
    let a: IpAddr = "10.1.2.3".parse().unwrap();
    let b: IpAddr = "fd00::1".parse().unwrap();
    assert!(record_pod(&pool, job, a, "uid-a").await.unwrap());
    assert!(
        !record_pod(&pool, job, b, "uid-b").await.unwrap(),
        "the second address is refused"
    );
    assert_eq!(
        job_liveness(&pool, job).await.unwrap(),
        JobLiveness::Live { pod_ip: Some(a) }
    );
    let uid: Option<String> =
        sqlx::query_scalar("SELECT pod_uid FROM egress_workload WHERE job_id = $1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(uid.as_deref(), Some("uid-a"));

    let other = live(&pool).await;
    end_jobs(&pool, &[other]).await.unwrap();
    assert!(
        !record_pod(&pool, other, a, "uid").await.unwrap(),
        "an ended row takes no address"
    );
    assert!(
        !record_pod(&pool, Uuid::new_v4(), a, "uid").await.unwrap(),
        "an unknown id takes none"
    );
    assert_eq!(
        job_liveness(&pool, other).await.unwrap(),
        JobLiveness::Ended
    );
}

#[tokio::test]
async fn registration_reports_a_live_row_only() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let u = user(&pool).await;
    let job = Uuid::new_v4();
    assert_eq!(
        register_live_workload(&pool, &wl(job, u)).await.unwrap(),
        RegisterOutcome::Live
    );
    assert_eq!(
        register_live_workload(&pool, &wl(job, u)).await.unwrap(),
        RegisterOutcome::Live,
        "a repeat of a live row is live"
    );
    end_jobs(&pool, &[job]).await.unwrap();
    assert_eq!(
        register_live_workload(&pool, &wl(job, u)).await.unwrap(),
        RegisterOutcome::Ended,
        "a reused id is ended"
    );

    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    let fresh = Uuid::new_v4();
    assert_eq!(
        register_live_workload(&pool, &wl(fresh, u)).await.unwrap(),
        RegisterOutcome::ErasedPrincipal
    );
    assert_eq!(
        job_liveness(&pool, fresh).await.unwrap(),
        JobLiveness::Unknown
    );
}

#[tokio::test]
async fn job_liveness_table() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let bare = live(&pool).await;
    let addressed = live(&pool).await;
    let ended = live(&pool).await;
    let v6: IpAddr = "fd00::0:1".parse().unwrap();
    assert!(record_pod(&pool, addressed, v6, "u").await.unwrap());
    end_jobs(&pool, &[ended]).await.unwrap();
    assert_eq!(
        job_liveness(&pool, bare).await.unwrap(),
        JobLiveness::Live { pod_ip: None }
    );
    assert_eq!(
        job_liveness(&pool, addressed).await.unwrap(),
        JobLiveness::Live { pod_ip: Some(v6) }
    );
    assert_eq!(
        job_liveness(&pool, ended).await.unwrap(),
        JobLiveness::Ended
    );
    assert_eq!(
        job_liveness(&pool, Uuid::new_v4()).await.unwrap(),
        JobLiveness::Unknown
    );
}

#[tokio::test]
async fn end_jobs_binds_at_most_500_ids_per_statement_by_the_caller() {
    assert_eq!(MAX_END_BATCH, 500);
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let a = live(&pool).await;
    let b = live(&pool).await;
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        end_jobs(&mut *tx, &[a, b]).await.unwrap(),
        2,
        "usable inside a transaction"
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn live_rows_older_than_pages_by_cursor_and_skips_ended_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut jobs = Vec::new();
    for age in [3, 2, 1] {
        let j = live(&pool).await;
        sqlx::query("UPDATE egress_workload SET created_at = now() - make_interval(hours => $2) WHERE job_id = $1").bind(j).bind(age).execute(&pool).await.unwrap();
        jobs.push(j);
    }
    let young = live(&pool).await;
    let gone = live(&pool).await;
    sqlx::query(
        "UPDATE egress_workload SET created_at = now() - interval '5 hours' WHERE job_id = $1",
    )
    .bind(gone)
    .execute(&pool)
    .await
    .unwrap();
    end_jobs(&pool, &[gone]).await.unwrap();

    let age = Duration::from_secs(1800);
    let p1 = live_rows_older_than(&pool, age, None, 2).await.unwrap();
    assert_eq!(
        p1.iter().map(|r| r.job_id).collect::<Vec<_>>(),
        vec![jobs[0], jobs[1]]
    );
    let last = p1.last().unwrap();
    let p2 = live_rows_older_than(&pool, age, Some((last.created_at, last.job_id)), 2)
        .await
        .unwrap();
    assert_eq!(
        p2.iter().map(|r| r.job_id).collect::<Vec<_>>(),
        vec![jobs[2]]
    );
    assert!(!p1
        .iter()
        .chain(&p2)
        .any(|r| r.job_id == young || r.job_id == gone));
}

#[tokio::test]
async fn retention_never_prunes_a_live_row_and_waits_for_the_token_lifetime() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let thirty = Duration::from_secs(30 * 86_400);
    let mk = |end_secs: Option<i64>| {
        let pool = pool.clone();
        async move {
            let j = live(&pool).await;
            sqlx::query("UPDATE egress_workload SET created_at = now() - interval '400 days' WHERE job_id = $1").bind(j).execute(&pool).await.unwrap();
            if let Some(s) = end_secs {
                sqlx::query("UPDATE egress_workload SET ended_at = now() - make_interval(secs => $2) WHERE job_id = $1")
                    .bind(j)
                    .bind(s as f64)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            j
        }
    };
    let day30 = 30 * 86_400;
    let kept_young = mk(Some(day30 + 604_859 - 30)).await; // 30 s inside the window
    let pruned = mk(Some(day30 + 604_861 + 30)).await;
    let live_old = mk(None).await;
    let named = mk(Some(day30 + 604_861 + 30)).await;
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, count, job_id, first_seen, last_seen) \
         VALUES ('broker', 'job:x', 'e', 'd:443', 'deny_list', 1, $1, now(), now())",
    )
    .bind(named)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        prune_egress_workloads_batch(&pool, thirty, 100)
            .await
            .unwrap(),
        1
    );
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT job_id FROM egress_workload")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(!left.contains(&pruned));
    for j in [kept_young, live_old, named] {
        assert!(left.contains(&j), "{j} must be kept");
    }
}

#[tokio::test]
async fn principal_erase_deletes_the_rows() {
    use kubeclaw_store::principal_erase::erase_principal_rows;
    use kubeclaw_store::PrincipalId;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let victim = user(&pool).await;
    let admin = user(&pool).await;
    let job = Uuid::new_v4();
    assert_eq!(
        register_live_workload(&pool, &wl(job, victim))
            .await
            .unwrap(),
        RegisterOutcome::Live
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(victim)
        .execute(&pool)
        .await
        .unwrap();
    erase_principal_rows(&pool, victim, PrincipalId(admin), "admin")
        .await
        .unwrap();
    assert_eq!(
        job_liveness(&pool, job).await.unwrap(),
        JobLiveness::Unknown
    );
}

/// A running `job` task in a fresh conversation, with a live registry row whose id is the task id.
async fn running_job_in_conversation(pool: &PgPool, tag: &str) -> (Uuid, Uuid) {
    use kubeclaw_store::conversation::load_or_create_conversation;
    let ty = format!("{tag}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(tag)
        .bind(&ty)
        .execute(pool)
        .await
        .unwrap();
    let conv = load_or_create_conversation(pool, tag, "room")
        .await
        .unwrap();
    let principal = user(pool).await;
    let task: Uuid = sqlx::query_scalar(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
                           conversation_id, origin_turn_id, description, status, delivery_status, deadline_at) \
         VALUES ($1, 'job', 'slow', 'job:' || $1::text, 'job:' || $1::text, $2, $3, 'room', $4, 't0', 'work', 'running', 'none', \
                 now() + interval '1 hour') RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(principal)
    .bind(tag)
    .bind(conv.0)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut w = wl(task, principal);
    w.task_id = Some(task);
    assert_eq!(
        register_live_workload(pool, &w).await.unwrap(),
        RegisterOutcome::Live
    );
    (conv.0, task)
}

#[tokio::test]
async fn deleting_a_conversation_ends_the_rows_of_its_running_job_tasks() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (conv, task) = running_job_in_conversation(&pool, "chan-a").await;
    let (_other_conv, other_task) = running_job_in_conversation(&pool, "chan-b").await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled");
    assert!(
        ended_at(&pool, task).await.is_some(),
        "the row ended with the task"
    );
    assert!(
        ended_at(&pool, other_task).await.is_none(),
        "another conversation's row is untouched"
    );
}

#[tokio::test]
async fn a_live_row_reports_its_age_by_the_database_clock() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let job = live(&pool).await;
    sqlx::query(
        "UPDATE egress_workload SET created_at = now() - interval '700 seconds' WHERE job_id = $1",
    )
    .bind(job)
    .execute(&pool)
    .await
    .unwrap();
    let rows = live_rows_older_than(&pool, Duration::from_secs(60), None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        (700..705).contains(&rows[0].age_secs),
        "{}",
        rows[0].age_secs
    );
}

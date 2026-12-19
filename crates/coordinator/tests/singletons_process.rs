//! Process-level singleton tests (HA R4, Task 6): REAL `kubeclaw-coordinator` binaries on one database. One leader at a time,
//! leadership moves when the leader's SESSION is killed, and due schedules fire exactly once across two processes. Every wait polls a
//! table, a metric or the log with a deadline.

mod common;

use std::time::Duration;

use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{insert_instance_and_user, replica_id, seed_due_schedule, until, START};
use sqlx::PgPool;
use uuid::Uuid;

const LEADER: &str = "kubeclaw_coordinator_leader";
const LEADER_TRY_OK: &str = "kubeclaw_loop_passes_total{loop=\"leader_try\",result=\"ok\"}";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn active(url: &str, stub: &LlmStub) -> Coordinator {
    Coordinator::launch_active_with(
        url,
        &[
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url()),
            ("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500"),
        ],
    )
}

fn logs(a: &Coordinator, b: &Coordinator) -> String {
    format!("A:\n{}\nB:\n{}", a.log(), b.log())
}

fn gauge(c: &Coordinator) -> f64 {
    c.metric(LEADER).unwrap_or(0.0)
}

/// The backend pid holding the singleton advisory lock, once somebody does.
async fn lock_holder(pool: &PgPool) -> Option<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND ((classid::bigint << 32) | objid::bigint) = hashtextextended('kubeclaw-coordinator-singleton', 0)",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exactly_one_process_leads_and_leadership_moves_when_the_leaders_session_is_killed() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let (mut a, mut b) = (active(&url, &stub), active(&url, &stub));
    a.wait_ready(START);
    b.wait_ready(START);
    until("exactly one leader", || async {
        ((gauge(&a) + gauge(&b)) == 1.0).then_some(())
    })
    .await;
    let pid = until("the lock holder", || async { lock_holder(&pool).await }).await;
    let (a_leads, b_leads) = (gauge(&a) == 1.0, gauge(&b) == 1.0);
    assert!(a_leads != b_leads, "{}", logs(&a, &b));
    let (leader, survivor) = if a_leads { (&mut a, &b) } else { (&mut b, &a) };
    assert_eq!(gauge(survivor), 0.0);

    let killed: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(killed);
    let st = leader.wait_exit(Duration::from_secs(15));
    assert_eq!(st.code(), Some(70), "{}", leader.log());
    until("the survivor leads", || async {
        (gauge(survivor) == 1.0).then_some(())
    })
    .await;
    let base = survivor.metric(LEADER_TRY_OK).unwrap_or(0.0);
    until("the survivor's leader_try pass advances", || async {
        (survivor.metric(LEADER_TRY_OK).unwrap_or(0.0) >= base + 3.0).then_some(())
    })
    .await;
}

async fn schedule_count(pool: &PgPool, sql: &str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_due_schedule_fires_exactly_once_across_two_active_processes() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    stub.release_first();
    let (mut a, mut b) = (active(&url, &stub), active(&url, &stub));
    a.wait_ready(START);
    b.wait_ready(START);
    replica_id(&pool, &a.grpc).await;
    replica_id(&pool, &b.grpc).await;
    let user = insert_instance_and_user(&pool, "chan-s").await;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(seed_due_schedule(&pool, "chan-s", user, &format!("conv-{i}"), "tick").await);
    }

    until("every schedule fired", || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM schedule WHERE id = ANY($1) AND last_turn_id IS NOT NULL",
        )
        .bind(&ids)
        .fetch_one(&pool)
        .await
        .unwrap();
        (n == 5).then_some(())
    })
    .await;
    // Two more scheduler ticks of each process (5 s apiece): a double fire would show by now.
    tokio::time::sleep(Duration::from_secs(12)).await;
    until("every scheduled turn ended", || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM turn WHERE kind = 'scheduled' AND state = 'ended'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        (n == 5).then_some(())
    })
    .await;
    let ctx = logs(&a, &b);
    let turns: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE kind = 'scheduled'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(turns, 5, "{ctx}");
    assert_eq!(stub.calls(), 5, "{ctx}");
    for id in &ids {
        let allows = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'allow'",
        )
        .bind(format!("schedule:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(allows, 1, "schedule {id}\n{ctx}");
        let next = schedule_count(
            &pool,
            "SELECT count(*) FROM schedule WHERE id = $1 AND next_fire_at = 'infinity'",
            *id,
        )
        .await;
        assert_eq!(next, 1, "schedule {id}\n{ctx}");
    }
}

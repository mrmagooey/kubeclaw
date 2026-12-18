//! Process-level replica tests (HA R1): the REAL `kubeclaw-coordinator` binary against a real Postgres, one fresh database per test.
//! Single mode, and active mode behind the hidden gate (`KUBECLAW_COORDINATOR_MODE=active` plus `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1`).
//! Nothing sleeps on timing: every wait polls the metrics, the routes or the table. The file is self-serialised (`SERIAL`: each test spawns up to
//! two processes), so default test threads are fine. The existing `startup_modes.rs` refusal tests are the pin for the other exit codes.

mod common;

use std::time::{Duration, Instant};

use common::binary::{http_get, Coordinator};
use kubeclaw_store::coordinator_instance::{self as ci, InstanceView};
use kubeclaw_store::singleton::{
    instance_lock_name, lock_held_by, lock_key, lock_key_for, lock_takeable,
};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

const START: Duration = Duration::from_secs(60);

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn until<T, F, Fut>(timeout: Duration, what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn pool_of(url: &str) -> PgPool {
    PgPool::connect(url).await.unwrap()
}

/// The `n` live rows once that many exist.
async fn rows(pool: &PgPool, n: usize, what: &str) -> Vec<InstanceView> {
    until(START, what, || async {
        let r = ci::list(pool).await.ok()?;
        (r.len() >= n).then_some(r)
    })
    .await
}

async fn ready_row(pool: &PgPool, id: Uuid) -> InstanceView {
    until(START, "ready_since set", || async {
        ci::list(pool)
            .await
            .ok()?
            .into_iter()
            .find(|r| r.id == id && r.ready_since.is_some())
    })
    .await
}

async fn takeable(conn: &mut PgConnection, name: &str) -> bool {
    let key = lock_key_for(conn, name).await.unwrap();
    lock_takeable(conn, key).await.unwrap()
}

async fn instance_takeable(conn: &mut PgConnection, id: Uuid) -> bool {
    takeable(conn, &instance_lock_name(id)).await
}

async fn singleton_takeable(conn: &mut PgConnection) -> bool {
    let key = lock_key(conn).await.unwrap();
    lock_takeable(conn, key).await.unwrap()
}

/// How many sessions hold the advisory lock `key`.
async fn holders(conn: &mut PgConnection, key: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND granted \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND classid = (($1::bigint >> 32) & 4294967295)::bigint::oid AND objid = ($1::bigint & 4294967295)::bigint::oid",
    )
    .bind(key)
    .fetch_one(conn)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn single_mode_registers_a_row_holds_both_locks_and_reports_ready() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut c = Coordinator::launch(&url, &[]);
    c.wait_ready(START);
    let pool = pool_of(&url).await;
    let all = rows(&pool, 1, "the row").await;
    assert_eq!(all.len(), 1);
    let r = ready_row(&pool, all[0].id).await;
    assert_eq!(r.mode, "single");
    let since = chrono::Utc::now() - r.ready_since.unwrap();
    assert!(
        since < chrono::Duration::seconds(60),
        "ready_since is stale: {since}"
    );
    assert!(r.stopped_at.is_none());
    assert_eq!(http_get(&c.blob, "/readyz").map(|r| r.0), Some(200));
    assert_eq!(c.metric("kubeclaw_coordinator_singleton_held"), Some(1.0));
    let mut conn = PgConnection::connect(&url).await.unwrap();
    assert!(
        !singleton_takeable(&mut conn).await,
        "the singleton lock is held"
    );
    assert!(
        !instance_takeable(&mut conn, r.id).await,
        "the instance lock is held"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_active_processes_register_distinct_rows_and_elect_one_leader() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut a = Coordinator::launch_active(&url);
    let mut b = Coordinator::launch_active(&url);
    a.wait_ready(START);
    b.wait_ready(START);
    let pool = pool_of(&url).await;
    let all = until(START, "two ready live rows", || async {
        let r = ci::list_alive(&pool).await.ok()?;
        (r.len() == 2 && r.iter().all(|x| x.ready_since.is_some())).then_some(r)
    })
    .await;
    assert_ne!(all[0].id, all[1].id);
    assert!(all.iter().all(|r| r.mode == "active"));
    let ports: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT gateway_port, grpc_port FROM coordinator_instance ORDER BY gateway_port",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_ne!(ports[0].0, ports[1].0, "gateway ports differ");
    assert_ne!(ports[0].1, ports[1].1, "grpc ports differ");
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let key = lock_key(&mut conn).await.unwrap();
    let (a_ref, b_ref) = (&a, &b);
    until(START, "exactly one leader", || async {
        let n = a_ref.metric("kubeclaw_coordinator_leader")?
            + b_ref.metric("kubeclaw_coordinator_leader")?;
        (n == 1.0).then_some(())
    })
    .await;
    assert_eq!(
        holders(&mut conn, key).await,
        1,
        "the singleton key is granted exactly once"
    );
    // Stable: still exactly one a moment later.
    let n = a.metric("kubeclaw_coordinator_leader").unwrap()
        + b.metric("kubeclaw_coordinator_leader").unwrap();
    assert_eq!(n, 1.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminating_an_active_replicas_instance_session_exits_it_70_and_frees_its_lock() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut a = Coordinator::launch_active(&url);
    a.wait_ready(START);
    let pool = pool_of(&url).await;
    let id = rows(&pool, 1, "the row").await[0].id;
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let key = lock_key_for(&mut conn, &instance_lock_name(id))
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND granted \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND classid = (($1::bigint >> 32) & 4294967295)::bigint::oid AND objid = ($1::bigint & 4294967295)::bigint::oid",
    )
    .bind(key)
    .fetch_one(&mut conn)
    .await
    .expect("one backend holds the instance key");
    assert!(lock_held_by(&mut conn, pid, key).await.unwrap());
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&mut conn)
        .await
        .unwrap();
    let st = a.wait_exit(Duration::from_secs(15));
    assert_eq!(st.code(), Some(70), "{st}\n{}", a.log());
    assert!(
        instance_takeable(&mut conn, id).await,
        "its instance lock is free"
    );
    let row = ci::list(&pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert!(
        row.stopped_at.is_none(),
        "a lost session leaves the row unstopped"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_cleanly_sets_stopped_at_and_frees_the_instance_lock() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut c = Coordinator::launch(&url, &[]);
    c.wait_ready(START);
    let pool = pool_of(&url).await;
    let id = ready_row(&pool, rows(&pool, 1, "the row").await[0].id)
        .await
        .id;
    c.sigterm();
    let st = c.wait_exit(Duration::from_secs(60));
    assert_eq!(st.code(), Some(0), "{st}\n{}", c.log());
    let row = ci::list(&pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert!(row.stopped_at.is_some(), "stopped_at is set");
    assert!(row.ready_since.is_none(), "ready_since is cleared");
    let mut conn = PgConnection::connect(&url).await.unwrap();
    assert!(instance_takeable(&mut conn, id).await);
    assert!(!ci::is_alive(&pool, id).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_row_exists_leaves_a_row_peers_see_as_dead() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut c = Coordinator::launch_active(&url);
    let pool = pool_of(&url).await;
    let id = rows(&pool, 1, "the row").await[0].id;
    c.child.kill().unwrap();
    c.child.wait().unwrap();
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !instance_takeable(&mut conn, id).await {
        assert!(
            Instant::now() < deadline,
            "the instance lock never became takeable"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = ci::list(&pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert!(row.stopped_at.is_none(), "a crash never writes stopped_at");
    assert!(
        ci::is_alive(&pool, id).await.unwrap(),
        "the row stays inside the 15 s window"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn active_without_the_gate_exits_non_zero_before_touching_the_database_and_names_both_variables(
) {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    let mut c = Coordinator::launch(&url, &[("KUBECLAW_COORDINATOR_MODE", "active")]);
    let st = c.wait_exit(Duration::from_secs(30));
    assert!(!st.success(), "{st}");
    let log = c.log();
    assert!(
        log.contains("KUBECLAW_COORDINATOR_MODE") && log.contains("KUBECLAW_UNSTABLE_ALLOW_ACTIVE"),
        "{log}"
    );
    assert!(!c.grpc_accepts());
    let pool = pool_of(&url).await;
    let migrated: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(migrated.is_none(), "the database was touched");
}

#[tokio::test(flavor = "multi_thread")]
async fn active_without_a_pod_ip_exits_70_before_touching_the_database_and_names_the_variable() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    for ip in [None, Some("")] {
        let mut env = vec![
            ("KUBECLAW_COORDINATOR_MODE", "active"),
            ("KUBECLAW_UNSTABLE_ALLOW_ACTIVE", "1"),
        ];
        env.extend(ip.map(|v| ("KUBECLAW_POD_IP", v)));
        let mut c = Coordinator::launch(&url, &env);
        let st = c.wait_exit(Duration::from_secs(30));
        assert_eq!(st.code(), Some(70), "{st}: {}", c.log());
        assert!(c.log().contains("KUBECLAW_POD_IP"), "{}", c.log());
        assert!(!c.grpc_accepts());
    }
    let pool = pool_of(&url).await;
    let migrated: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(migrated.is_none(), "the database was touched");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_mode_value_is_refused() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    for bad in ["Active", "ha", "true"] {
        let mut c = Coordinator::launch(
            &url,
            &[
                ("KUBECLAW_COORDINATOR_MODE", bad),
                ("KUBECLAW_UNSTABLE_ALLOW_ACTIVE", "1"),
            ],
        );
        let st = c.wait_exit(Duration::from_secs(30));
        assert!(!st.success(), "{bad}: {st}");
        assert!(
            c.log().contains("KUBECLAW_COORDINATOR_MODE"),
            "{bad}: {}",
            c.log()
        );
        assert!(!c.grpc_accepts());
    }
    let pool = pool_of(&url).await;
    let migrated: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(migrated.is_none(), "the database was touched");
}

async fn seed_turn_and_approval(pool: &PgPool, owner: Uuid) -> (Uuid, Uuid) {
    use kubeclaw_store::approval_request::{self as ar, NewApproval};
    use kubeclaw_store::conversation::{claim_or_load, Claimed};
    use kubeclaw_store::turn::{self as turn_store, TurnKind};
    let ty = "proc-type";
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('proc-chan', $1, '{}'::jsonb, NULL)")
        .bind(ty)
        .execute(pool)
        .await
        .unwrap();
    let user = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user)
        .bind(format!("user-{user}"))
        .execute(pool)
        .await
        .unwrap();
    let conv = match claim_or_load(pool, "proc-chan", "conv-1", user, true)
        .await
        .unwrap()
    {
        Claimed::Owned(row) => row.id,
        other => panic!("{other:?}"),
    };
    let turn = Uuid::new_v4();
    let new = kubeclaw_coordinator::turn::durable::running_row(
        owner,
        TurnKind::Inbound,
        turn,
        "proc-chan",
        "conv-1",
        user,
        conv.0,
        "src-1".into(),
    );
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    let approval = Uuid::new_v4();
    ar::insert(
        pool,
        &NewApproval {
            id: approval,
            principal: user,
            turn_id: turn.to_string(),
            channel_instance: "proc-chan".into(),
            conversation_ref: "conv-1".into(),
            tool: "mail__send".into(),
            source: serde_json::json!({"kind": "registry"}),
            reasons: serde_json::json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    (turn, approval)
}

type TurnSnap = (String, Uuid, chrono::DateTime<chrono::Utc>, Option<String>);

async fn snapshot(
    pool: &PgPool,
    turn: Uuid,
    approval: Uuid,
) -> (TurnSnap, (String, Option<String>)) {
    let t = sqlx::query_as(
        "SELECT state, owner_instance, lease_until, end_reason FROM turn WHERE id = $1",
    )
    .bind(turn)
    .fetch_one(pool)
    .await
    .unwrap();
    let a = kubeclaw_store::approval_request::get(pool, approval)
        .await
        .unwrap()
        .unwrap();
    (t, (a.state, a.resolution))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_active_starter_leaves_a_live_peers_running_turn_and_pending_approval_alone() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = pool_of(&url).await;
    let mut a = Coordinator::launch_active(&url);
    a.wait_ready(START);
    let a_id = ready_row(&pool, rows(&pool, 1, "A's row").await[0].id)
        .await
        .id;
    let (turn, approval) = seed_turn_and_approval(&pool, a_id).await;
    let before = snapshot(&pool, turn, approval).await;
    assert_eq!(before.0 .0, "running");
    assert_eq!(before.1 .0, "pending");
    let mut b = Coordinator::launch_active(&url);
    b.wait_ready(START);
    assert_eq!(
        snapshot(&pool, turn, approval).await,
        before,
        "B's startup touched A's rows"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        snapshot(&pool, turn, approval).await,
        before,
        "A's rows changed after B's startup"
    );
    assert!(a.exited().is_none() && b.exited().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn healthz_is_200_and_readyz_is_503_while_migrations_are_blocked() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut holder = PgConnection::connect(&url).await.unwrap();
    sqlx::query("BEGIN").execute(&mut holder).await.unwrap();
    sqlx::query("LOCK TABLE _sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut holder)
        .await
        .unwrap();
    let mut c = Coordinator::launch(&url, &[]);
    let blob = c.blob.clone();
    until(START, "/healthz 200", || async {
        matches!(http_get(&blob, "/healthz"), Some((200, _))).then_some(())
    })
    .await;
    let (code, body) = http_get(&c.blob, "/readyz").expect("readyz answers");
    assert_eq!(code, 503);
    assert!(body.contains("starting"), "{body}");
    assert!(!c.grpc_accepts(), "gRPC must not listen while migrating");
    assert!(c.exited().is_none(), "{}", c.log());
    sqlx::query("COMMIT").execute(&mut holder).await.unwrap();
    c.wait_ready(START);
    assert!(c.grpc_accepts());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_with_an_unknown_newer_migration_exits_non_zero_and_never_serves() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = pool_of(&url).await;
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99999, 'from the future', true, '\\x00'::bytea, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut c = Coordinator::launch(&url, &[]);
    let blob = c.blob.clone();
    let deadline = Instant::now() + Duration::from_secs(60);
    let st = loop {
        assert!(
            !matches!(http_get(&blob, "/readyz"), Some((200, _))),
            "became ready on a database with an unknown migration"
        );
        assert!(!c.grpc_accepts(), "gRPC listened");
        if let Some(st) = c.exited() {
            break st;
        }
        assert!(Instant::now() < deadline, "did not exit\n{}", c.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(st.code(), Some(70), "{st}\n{}", c.log());
    let log = c.log();
    assert!(
        log.contains("99999"),
        "stderr must name the missing migration: {log}"
    );
    assert!(
        ci::list(&pool).await.unwrap().is_empty(),
        "no coordinator_instance row"
    );
    eprintln!("UNKNOWN-MIGRATION exit={:?}\n{log}", st.code());
}

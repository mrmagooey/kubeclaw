//! HA R5 Task 7: the admin-state prune pass is leader-gated; a follower deletes nothing, a leader and a single-mode gate delete expired
//! sessions and idle limiter rows, and live sessions and backed-off keys survive.

use kubeclaw_coordinator::admin_prune;
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::supervise;
use sqlx::PgPool;
use tokio::sync::Mutex;

/// The pass counters are process-global; each test asserts a delta under this guard.
static SERIAL: Mutex<()> = Mutex::const_new(());

async fn seed(pool: &PgPool) {
    let user: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('prune-it', 'active') RETURNING id"#,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for (hash, expiry) in [
        (1u8, "now() - interval '1 hour'"),
        (2u8, "now() + interval '1 hour'"),
    ] {
        sqlx::query(&format!("INSERT INTO admin_session (token_hash, principal, issued_at, expires_at) VALUES ($1, $2, now() - interval '2 hours', {expiry})"))
            .bind(vec![hash])
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
    }
    for sql in [
        "INSERT INTO login_attempt (key, updated_at) VALUES ('user:idle', now() - interval '1 day')",
        "INSERT INTO login_attempt (key, failures, backoff_until, updated_at) VALUES ('user:backed-off', 6, now() + interval '10 minutes', now() - interval '1 day')",
        "INSERT INTO login_attempt (key, updated_at) VALUES ('user:fresh', now())",
        "INSERT INTO code_attempt (key, updated_at) VALUES ('code:idle', now() - interval '1 day')",
        "INSERT INTO code_attempt (key, blocked_until, updated_at) VALUES ('code:blocked', now() + interval '10 minutes', now() - interval '1 day')",
        "INSERT INTO code_attempt (key, updated_at) VALUES ('code:fresh', now())",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

async fn counts(pool: &PgPool) -> (i64, i64, i64) {
    let one = |t: &'static str| async move {
        sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {t}"))
            .fetch_one(pool)
            .await
            .unwrap()
    };
    (
        one("admin_session").await,
        one("login_attempt").await,
        one("code_attempt").await,
    )
}

fn ok_passes(name: &str) -> u64 {
    let mut out = String::new();
    supervise::render(&mut out);
    let prefix = format!("kubeclaw_loop_passes_total{{loop=\"{name}\",result=\"ok\"}} ");
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim().parse().unwrap())
        .unwrap_or(0)
}

#[tokio::test]
async fn a_follower_pass_deletes_nothing_and_reports_ok() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool).await;
    let handle = supervise::register("admin_prune_follower_test");
    let before = ok_passes("admin_prune_follower_test");
    admin_prune::pass(&pool, &LeaderGate::follower(), &handle).await;
    assert_eq!(counts(&pool).await, (2, 3, 3));
    assert_eq!(ok_passes("admin_prune_follower_test"), before + 1);
}

#[tokio::test]
async fn prune_once_deletes_expired_sessions_and_idle_limiter_rows_but_keeps_live_ones() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool).await;
    // Calls `prune_once` directly. The leader-gated pass is not process-tested (hourly period, no override); follower gating is covered by
    // `a_follower_pass_deletes_nothing_and_reports_ok`.
    let counts_done = admin_prune::prune_once(&pool).await.unwrap();
    assert_eq!(
        counts_done,
        admin_prune::PruneCounts {
            sessions: 1,
            login: 1,
            code: 1
        }
    );
    assert_eq!(counts(&pool).await, (1, 2, 2));
    let live: Vec<String> = sqlx::query_scalar("SELECT key FROM login_attempt ORDER BY key")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(live, ["user:backed-off", "user:fresh"]);
    let live: Vec<String> = sqlx::query_scalar("SELECT key FROM code_attempt ORDER BY key")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(live, ["code:blocked", "code:fresh"]);
}

#[tokio::test]
async fn a_single_mode_gate_prunes() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed(&pool).await;
    let handle = supervise::register("admin_prune_single_test");
    let before = ok_passes("admin_prune_single_test");
    admin_prune::pass(&pool, &LeaderGate::always(), &handle).await;
    assert_eq!(counts(&pool).await, (1, 2, 2));
    assert_eq!(ok_passes("admin_prune_single_test"), before + 1);
}

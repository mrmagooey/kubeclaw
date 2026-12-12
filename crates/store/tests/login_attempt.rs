//! The login limiter rows (HA-D19): the semantics of the former in-memory `LoginLimiter`, on the database.

use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::login_attempt::{
    backoff_secs, fail_at, key_counts, prune_idle, reserve_at, succeed_at, Caps, Reserve,
    MAX_BACKOFF_SECS,
};
use sqlx::PgPool;
use std::time::Duration as Std;

fn t0() -> DateTime<Utc> {
    Utc::now()
}

fn at(t: DateTime<Utc>, s: i64) -> Option<DateTime<Utc>> {
    Some(t + Duration::seconds(s))
}

async fn fail_n(pool: &PgPool, user: &str, ip: &str, n: u32, now: Option<DateTime<Utc>>) {
    for _ in 0..n {
        fail_at(pool, now, Some(user), ip, Caps::default())
            .await
            .unwrap();
    }
}

async fn check(pool: &PgPool, user: &str, ip: &str, now: Option<DateTime<Utc>>) -> Option<Std> {
    match reserve_at(pool, now, Some(user), ip, Caps::default())
        .await
        .unwrap()
    {
        Reserve::Admitted => {
            kubeclaw_store::login_attempt::release_at(pool, Some(user), ip)
                .await
                .unwrap();
            None
        }
        Reserve::Refused { wait, .. } => Some(wait),
    }
}

#[test]
fn backoff_doubles_per_failure_and_caps_at_fifteen_minutes() {
    assert_eq!(backoff_secs(5), 1);
    assert_eq!(backoff_secs(6), 2);
    assert_eq!(backoff_secs(7), 4);
    assert_eq!(backoff_secs(14), 512);
    assert_eq!(backoff_secs(15), MAX_BACKOFF_SECS);
    assert_eq!(backoff_secs(u32::MAX), MAX_BACKOFF_SECS);
}

#[tokio::test]
async fn four_failures_do_not_throttle_the_fifth_starts_a_one_second_backoff() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    fail_n(&pool, "alice", "1.1.1.1", 4, at(t, 0)).await;
    assert_eq!(check(&pool, "alice", "1.1.1.1", at(t, 0)).await, None);
    fail_n(&pool, "alice", "1.1.1.1", 1, at(t, 0)).await;
    assert_eq!(
        check(&pool, "alice", "1.1.1.1", at(t, 0)).await,
        Some(Std::from_secs(1))
    );
    assert_eq!(check(&pool, "alice", "1.1.1.1", at(t, 1)).await, None);
}

#[tokio::test]
async fn a_stale_reservation_counts_as_a_failure() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    for _ in 0..5 {
        assert_eq!(
            reserve_at(&pool, at(t, 0), Some("bob"), "ip", Caps::default())
                .await
                .unwrap(),
            Reserve::Admitted
        );
    }
    // Nothing resolves: the sixth is refused while the five are fresh.
    assert!(matches!(
        reserve_at(&pool, at(t, 1), Some("bob"), "ip", Caps::default())
            .await
            .unwrap(),
        Reserve::Refused { .. }
    ));
    let r = reserve_at(&pool, at(t, 61), Some("bob"), "ip", Caps::default())
        .await
        .unwrap();
    assert!(
        matches!(r, Reserve::Refused { wait, .. } if wait == Std::from_secs(1)),
        "{r:?}"
    );
    let (f, i): (i32, i32) =
        sqlx::query_as("SELECT failures, in_flight FROM login_attempt WHERE key = 'user:bob'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((f, i), (5, 0));
}

#[tokio::test]
async fn two_reserves_racing_on_a_new_key_with_four_failures_admit_exactly_one() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    // Four failures are recorded on the user key only through a different ip each, so the ip key stays fresh.
    for n in 0..4 {
        fail_at(
            &pool,
            at(t, 0),
            Some("carol"),
            &format!("ip{n}"),
            Caps::default(),
        )
        .await
        .unwrap();
    }
    let (a, b) = tokio::join!(
        reserve_at(&pool, at(t, 1), Some("carol"), "raceA", Caps::default()),
        reserve_at(&pool, at(t, 1), Some("carol"), "raceB", Caps::default()),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    let admitted = [&a, &b]
        .iter()
        .filter(|r| ***r == Reserve::Admitted)
        .count();
    assert_eq!(admitted, 1, "{a:?} {b:?}");
    assert!(matches!(a, Reserve::Refused { .. }) || matches!(b, Reserve::Refused { .. }));
}

#[tokio::test]
async fn success_resets_that_username_only_not_the_ip() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    fail_n(&pool, "alice", "ipA", 5, at(t, 0)).await;
    assert!(matches!(
        reserve_at(&pool, at(t, 2), Some("alice"), "ipA", Caps::default())
            .await
            .unwrap(),
        Reserve::Admitted
    ));
    succeed_at(&pool, at(t, 2), Some("alice"), "ipA")
        .await
        .unwrap();
    assert_eq!(check(&pool, "alice", "ipC", at(t, 2)).await, None);
    fail_n(&pool, "zed", "ipA", 1, at(t, 2)).await;
    assert!(
        check(&pool, "alice", "ipA", at(t, 2)).await.is_some(),
        "the ip keeps its failures"
    );
}

#[tokio::test]
async fn a_full_prefix_evicts_idle_rows_and_refuses_a_new_key_when_all_are_blocked() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let caps = Caps { max_entries: 20 };
    let t = t0();
    for i in 0..20 {
        sqlx::query("INSERT INTO login_attempt (key, failures, updated_at) VALUES ($1, 1, $2)")
            .bind(format!("user:u{i}"))
            .bind(t - Duration::seconds(100 - i))
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(
        reserve_at(&pool, at(t, 0), Some("new"), "ip", caps)
            .await
            .unwrap(),
        Reserve::Admitted
    );
    assert_eq!(
        key_counts(&pool).await.unwrap().0,
        20,
        "the oldest idle row made room"
    );
    let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM login_attempt WHERE key = 'user:u0'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(gone, 0);
    // Block every row: a further new key is refused and leaves no row behind.
    sqlx::query("UPDATE login_attempt SET backoff_until = $1 WHERE starts_with(key, 'user:')")
        .bind(t + Duration::seconds(600))
        .execute(&pool)
        .await
        .unwrap();
    let r = reserve_at(&pool, at(t, 1), Some("newer"), "ip2", caps)
        .await
        .unwrap();
    assert!(matches!(r, Reserve::Refused { .. }), "{r:?}");
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM login_attempt WHERE key IN ('user:newer', 'ip:ip2')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn prune_idle_removes_rows_idle_past_15_minutes_even_with_in_flight_and_keeps_active_backoffs(
) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (k, inflight, backoff) in [
        ("user:idle", 0, "-infinity"),
        ("user:idle_in_flight", 2, "-infinity"),
        ("user:backed_off", 0, "infinity"),
    ] {
        sqlx::query("INSERT INTO login_attempt (key, in_flight, backoff_until, updated_at) VALUES ($1, $2, $3::timestamptz, now() - interval '16 minutes')")
            .bind(k).bind(inflight).bind(backoff).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO login_attempt (key, updated_at) VALUES ('user:fresh', now())")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(prune_idle(&pool).await.unwrap(), 2);
    let mut left: Vec<String> = sqlx::query_scalar("SELECT key FROM login_attempt ORDER BY key")
        .fetch_all(&pool)
        .await
        .unwrap();
    left.sort();
    assert_eq!(left, ["user:backed_off", "user:fresh"]);
}

#[tokio::test]
async fn a_row_deleted_by_a_concurrent_success_never_refuses_a_login() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    for _ in 0..30 {
        // One reservation holds the (shared, proxy) ip row; its success deletes the row while another login reserves.
        assert_eq!(
            reserve_at(&pool, at(t, 0), None, "proxy", Caps::default())
                .await
                .unwrap(),
            Reserve::Admitted
        );
        let (s, r) = tokio::join!(
            succeed_at(&pool, at(t, 0), None, "proxy"),
            reserve_at(&pool, at(t, 0), None, "proxy", Caps::default()),
        );
        s.unwrap();
        assert_eq!(
            r.unwrap(),
            Reserve::Admitted,
            "a vanished row is not a full table"
        );
        kubeclaw_store::login_attempt::release_at(&pool, None, "proxy")
            .await
            .unwrap();
        sqlx::query("DELETE FROM login_attempt")
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn racing_reserves_on_a_brand_new_key_with_four_in_flight_admit_exactly_one() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    for n in 0..4 {
        assert_eq!(
            reserve_at(
                &pool,
                at(t, 0),
                Some("dave"),
                &format!("ip{n}"),
                Caps::default()
            )
            .await
            .unwrap(),
            Reserve::Admitted
        );
    }
    let (a, b) = tokio::join!(
        reserve_at(&pool, at(t, 1), Some("dave"), "raceA", Caps::default()),
        reserve_at(&pool, at(t, 1), Some("dave"), "raceB", Caps::default()),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(
        [&a, &b]
            .iter()
            .filter(|r| ***r == Reserve::Admitted)
            .count(),
        1,
        "{a:?} {b:?}"
    );
}

#[tokio::test]
async fn a_nul_byte_in_a_username_or_ip_is_a_normal_key_not_an_error() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    assert_eq!(
        reserve_at(&pool, at(t, 0), Some("a\0b"), "1.1.1.1\0", Caps::default())
            .await
            .unwrap(),
        Reserve::Admitted
    );
    fail_at(&pool, at(t, 0), Some("a\0b"), "1.1.1.1\0", Caps::default())
        .await
        .unwrap();
    succeed_at(&pool, at(t, 0), Some("a\0b"), "1.1.1.1\0")
        .await
        .unwrap();
}

#[tokio::test]
async fn an_empty_username_has_no_user_counter() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    assert_eq!(
        reserve_at(&pool, at(t, 0), Some(""), "ip", Caps::default())
            .await
            .unwrap(),
        Reserve::Admitted
    );
    fail_at(&pool, at(t, 0), Some(""), "ip", Caps::default())
        .await
        .unwrap();
    assert_eq!(key_counts(&pool).await.unwrap(), (0, 1));
}

#[tokio::test]
async fn a_backed_off_ip_refuses_a_never_seen_username_without_creating_its_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    fail_n(&pool, "alice", "9.9.9.9", 5, at(t, 0)).await;
    let (users_before, ips_before) = key_counts(&pool).await.unwrap();
    let same_as_known = reserve_at(&pool, at(t, 0), Some("alice"), "9.9.9.9", Caps::default())
        .await
        .unwrap();
    let Reserve::Refused { wait, .. } = reserve_at(
        &pool,
        at(t, 0),
        Some("never-seen"),
        "9.9.9.9",
        Caps::default(),
    )
    .await
    .unwrap() else {
        panic!("the backed-off ip must refuse")
    };
    assert!(wait > Std::ZERO && wait <= Std::from_secs(1));
    assert!(matches!(same_as_known, Reserve::Refused { .. }));
    assert_eq!(
        key_counts(&pool).await.unwrap(),
        (users_before, ips_before),
        "no `user:` row was created for the unknown username"
    );
}

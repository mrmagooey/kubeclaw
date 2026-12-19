//! The approval-code limiter rows (HA-D19): the sliding window of the former in-memory limiter.

use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::code_attempt::{blocked_at, code_key, record_failure_at};
use uuid::Uuid;

fn t0() -> DateTime<Utc> {
    Utc::now()
}

fn at(t: DateTime<Utc>, s: i64) -> Option<DateTime<Utc>> {
    Some(t + Duration::seconds(s))
}

#[tokio::test]
async fn nine_failures_do_not_block_the_tenth_does_for_600_seconds() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let k = code_key("i", "c", Uuid::from_u128(1));
    let t = t0();
    for i in 0..9 {
        record_failure_at(&pool, at(t, i), &k).await.unwrap();
        assert!(
            !blocked_at(&pool, at(t, i), &k).await.unwrap(),
            "failure {i}"
        );
    }
    record_failure_at(&pool, at(t, 9), &k).await.unwrap();
    assert!(blocked_at(&pool, at(t, 10), &k).await.unwrap());
    assert!(blocked_at(&pool, at(t, 9 + 599), &k).await.unwrap());
    assert!(
        !blocked_at(&pool, at(t, 9 + 601), &k).await.unwrap(),
        "the block ends"
    );
}

#[tokio::test]
async fn failures_older_than_the_window_do_not_add_up() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let k = code_key("i", "e", Uuid::from_u128(1));
    let t = t0();
    for i in 0..9 {
        record_failure_at(&pool, at(t, i * 100), &k).await.unwrap();
    }
    assert!(!blocked_at(&pool, at(t, 900), &k).await.unwrap());
}

#[tokio::test]
async fn keys_are_independent_per_instance_conversation_and_principal() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let t = t0();
    let k = code_key("i", "c", a);
    for i in 0..10 {
        record_failure_at(&pool, at(t, i), &k).await.unwrap();
    }
    assert!(blocked_at(&pool, at(t, 10), &k).await.unwrap());
    for other in [
        code_key("i", "c", b),
        code_key("i", "d", a),
        code_key("j", "c", a),
    ] {
        assert!(
            !blocked_at(&pool, at(t, 10), &other).await.unwrap(),
            "{other:?}"
        );
    }
}

#[tokio::test]
async fn an_expired_block_is_removed_on_the_next_check() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let k = code_key("i", "c", Uuid::from_u128(1));
    let t = t0();
    for i in 0..10 {
        record_failure_at(&pool, at(t, i), &k).await.unwrap();
    }
    let rows = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM code_attempt");
    assert_eq!(rows().fetch_one(&pool).await.unwrap(), 1);
    assert!(!blocked_at(&pool, at(t, 700), &k).await.unwrap());
    assert_eq!(rows().fetch_one(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn a_key_with_an_unit_separator_in_a_field_cannot_alias_another_key() {
    let p = Uuid::from_u128(1);
    assert_ne!(code_key("a\u{1f}b", "c", p), code_key("a", "b\u{1f}c", p));
    assert_ne!(code_key("a\\", "x", p), code_key("a", "\\x", p));
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = t0();
    let forged = code_key("a\u{1f}b", "c", p);
    for i in 0..10 {
        record_failure_at(&pool, at(t, i), &forged).await.unwrap();
    }
    assert!(blocked_at(&pool, at(t, 10), &forged).await.unwrap());
    assert!(!blocked_at(&pool, at(t, 10), &code_key("a", "b\u{1f}c", p))
        .await
        .unwrap());
}

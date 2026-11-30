//! `kubeclaw_store::quota`: the check-and-consume transaction, the put-bucket upsert under its advisory lock, and the
//! admin listing order the coordinator's `GET /admin/quota` relies on.
use std::time::Duration;

use kubeclaw_store::quota::{
    check_and_consume, delete_bucket, ensure_principal_bucket, list_buckets, put_bucket, BucketRow,
    BucketSubject, BucketWrites, PutBucketOutcome,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

/// Consume one token from every bucket that has one; refuse (roll back) when any is empty. Refill-free buckets only.
fn take_one(p: Option<BucketRow>, c: Option<BucketRow>) -> (bool, Option<BucketWrites>) {
    let ok = |b: Option<BucketRow>| b.map_or(true, |(t, ..)| t >= 1.0);
    if !ok(p) || !ok(c) {
        return (false, None);
    }
    (
        true,
        Some(BucketWrites {
            principal: p.map(|(t, ..)| t - 1.0),
            channel: c.map(|(t, ..)| t - 1.0),
        }),
    )
}

async fn tokens(pool: &PgPool, principal: Option<Uuid>, channel: Option<&str>, kind: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal IS NOT DISTINCT FROM $1 \
         AND channel_instance_id IS NOT DISTINCT FROM $2 AND kind = $3",
    )
    .bind(principal)
    .bind(channel)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn check_and_consume_takes_from_both_buckets_until_one_is_exhausted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "q", None, "active").await;
    insert_channel(&pool, "ch-q", "none").await;
    let p = BucketSubject::Principal(user);
    let c = BucketSubject::Channel("ch-q".into());
    assert_eq!(
        put_bucket(&pool, &p, "llm_turn", 2.0, 0.0).await.unwrap(),
        PutBucketOutcome::Created
    );
    assert_eq!(
        put_bucket(&pool, &c, "llm_turn", 5.0, 0.0).await.unwrap(),
        PutBucketOutcome::Created
    );

    // The decision sees both rows as loaded under FOR UPDATE.
    let seen = check_and_consume(&pool, user, Some("ch-q"), "llm_turn", |p, c| {
        ((p.map(|r| r.0), c.map(|r| r.0)), None)
    })
    .await
    .unwrap();
    assert_eq!(seen, (Some(2.0), Some(5.0)));

    for _ in 0..2 {
        assert!(
            check_and_consume(&pool, user, Some("ch-q"), "llm_turn", take_one)
                .await
                .unwrap()
        );
    }
    assert_eq!(tokens(&pool, Some(user), None, "llm_turn").await, 0.0);
    assert_eq!(tokens(&pool, None, Some("ch-q"), "llm_turn").await, 3.0);
    // Exhausted principal: refused, and the channel bucket is not consumed either (rolled back together).
    assert!(
        !check_and_consume(&pool, user, Some("ch-q"), "llm_turn", take_one)
            .await
            .unwrap()
    );
    assert_eq!(tokens(&pool, None, Some("ch-q"), "llm_turn").await, 3.0);
    // No channel given: the channel bucket is not loaded at all.
    let seen = check_and_consume(&pool, user, None, "llm_turn", |_, c| (c.is_none(), None))
        .await
        .unwrap();
    assert!(seen);
    // No bucket for this kind: both rows absent; writes of nothing commit fine.
    assert!(
        check_and_consume(&pool, user, Some("ch-q"), "tool_invocation", take_one)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn ensure_and_put_bucket_insert_then_update_with_the_balance_clamped() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "q", None, "active").await;
    assert!(ensure_principal_bucket(&pool, user, "llm_turn", 10.0, 1.0)
        .await
        .unwrap());
    assert!(
        !ensure_principal_bucket(&pool, user, "llm_turn", 99.0, 1.0)
            .await
            .unwrap(),
        "never touches a row"
    );
    assert_eq!(tokens(&pool, Some(user), None, "llm_turn").await, 10.0);

    let p = BucketSubject::Principal(user);
    assert_eq!(
        put_bucket(&pool, &p, "llm_turn", 4.0, 0.5).await.unwrap(),
        PutBucketOutcome::Updated
    );
    assert_eq!(
        tokens(&pool, Some(user), None, "llm_turn").await,
        4.0,
        "clamped to the new capacity"
    );
    assert_eq!(
        put_bucket(&pool, &p, "llm_turn", 8.0, 0.5).await.unwrap(),
        PutBucketOutcome::Updated
    );
    assert_eq!(
        tokens(&pool, Some(user), None, "llm_turn").await,
        4.0,
        "growing capacity does not refill"
    );
    assert_eq!(
        put_bucket(&pool, &p, "tool_invocation", 3.0, 0.0)
            .await
            .unwrap(),
        PutBucketOutcome::Created
    );
    assert_eq!(
        tokens(&pool, Some(user), None, "tool_invocation").await,
        3.0,
        "a new bucket starts full"
    );

    assert!(delete_bucket(&pool, &p, "tool_invocation").await.unwrap());
    assert!(!delete_bucket(&pool, &p, "tool_invocation").await.unwrap());
}

/// Put-bucket and consume on the same row from two tasks: the advisory lock plus `FOR UPDATE` serialise them, so every
/// round loses exactly the one consumed token (a lost update would leave it at the put's read value), and nothing
/// deadlocks. Two concurrent creates of a brand-new key both succeed (one Created, one Updated).
#[tokio::test]
async fn concurrent_put_bucket_and_consume_neither_lose_an_update_nor_deadlock() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "q", None, "active").await;
    let p = BucketSubject::Principal(user);
    put_bucket(&pool, &p, "llm_turn", 50.0, 0.0).await.unwrap();
    for round in 1..=20 {
        let (a, b) = (pool.clone(), pool.clone());
        let subject = p.clone();
        let put =
            tokio::spawn(async move { put_bucket(&a, &subject, "llm_turn", 50.0, 0.0).await });
        let take =
            tokio::spawn(
                async move { check_and_consume(&b, user, None, "llm_turn", take_one).await },
            );
        let (put, take) =
            tokio::time::timeout(Duration::from_secs(30), async { (put.await, take.await) })
                .await
                .expect("no deadlock");
        assert_eq!(put.unwrap().unwrap(), PutBucketOutcome::Updated);
        assert!(take.unwrap().unwrap());
        assert_eq!(
            tokens(&pool, Some(user), None, "llm_turn").await,
            50.0 - round as f64,
            "round {round}"
        );

        let key = BucketSubject::Channel(format!("ch-{round}"));
        insert_channel(&pool, &format!("ch-{round}"), "none").await;
        let (a, b) = (pool.clone(), pool.clone());
        let (k1, k2) = (key.clone(), key.clone());
        let one = tokio::spawn(async move { put_bucket(&a, &k1, "llm_call", 5.0, 0.0).await });
        let two = tokio::spawn(async move { put_bucket(&b, &k2, "llm_call", 5.0, 0.0).await });
        let mut outcomes = vec![one.await.unwrap().unwrap(), two.await.unwrap().unwrap()];
        outcomes.sort_by_key(|o| *o == PutBucketOutcome::Updated);
        assert_eq!(
            outcomes,
            [PutBucketOutcome::Created, PutBucketOutcome::Updated]
        );
    }
}

#[tokio::test]
async fn list_buckets_orders_by_kind_then_username_then_channel() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "ch-b", "none").await;
    insert_channel(&pool, "ch-a", "none").await;
    for kind in ["tool_invocation", "llm_turn"] {
        for s in [
            BucketSubject::Channel("ch-b".into()),
            BucketSubject::Principal(bob),
            BucketSubject::Channel("ch-a".into()),
            BucketSubject::Principal(alice),
        ] {
            put_bucket(&pool, &s, kind, 3.0, 0.25).await.unwrap();
        }
    }
    let rows = list_buckets(&pool).await.unwrap();
    let got: Vec<(String, Option<String>, Option<String>)> = rows
        .iter()
        .map(|r| {
            (
                r.kind.clone(),
                r.principal_username.clone(),
                r.channel_instance_id.clone(),
            )
        })
        .collect();
    let mut want = Vec::new();
    for kind in ["llm_turn", "tool_invocation"] {
        want.push((kind.to_string(), Some("alice".to_string()), None));
        want.push((kind.to_string(), Some("bob".to_string()), None));
        want.push((kind.to_string(), None, Some("ch-a".to_string())));
        want.push((kind.to_string(), None, Some("ch-b".to_string())));
    }
    assert_eq!(got, want);
    assert!(rows
        .iter()
        .all(|r| r.tokens == 3.0 && r.capacity == 3.0 && r.refill_per_second == 0.25));
}

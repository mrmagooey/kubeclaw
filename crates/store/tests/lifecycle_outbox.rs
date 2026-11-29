//! #99: the principal-lifecycle outbox (`kubeclaw_store::lifecycle_outbox`) and migration 0047.

use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::capability::load_capability_manifest;
use kubeclaw_store::lifecycle_outbox::{
    enqueue_in_tx, hook_names, lease_due, mark_delivered, mark_gave_up, mark_retry, EVENTS,
};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_cap(pool: &PgPool, name: &str, hooks: &[&str]) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ($1, $2, $3, '{}'::text[], $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(&hooks)
    .execute(pool)
    .await
    .unwrap();
}

async fn enqueue(pool: &PgPool, principal: Uuid, event: &str) -> u64 {
    let mut tx = pool.begin().await.unwrap();
    let n = enqueue_in_tx(&mut tx, principal, event, Utc::now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    n
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn the_event_names_and_hook_names_are_exact() {
    assert_eq!(EVENTS, ["disabled", "enabled", "erased"]);
    for e in EVENTS {
        assert_eq!(
            hook_names(e),
            Some([
                format!("kubeclaw.on_principal_{e}").leak() as &str,
                format!("kubeclaw/on_principal_{e}").leak() as &str,
            ])
        );
    }
    assert_eq!(hook_names("bogus"), None);
}

#[tokio::test]
async fn enqueue_matches_either_spelling_and_a_capability_declaring_both_once() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "slash", &["kubeclaw/on_principal_erased"]).await;
    insert_cap(&pool, "dotted", &["kubeclaw.on_principal_erased"]).await;
    insert_cap(
        &pool,
        "both",
        &[
            "kubeclaw/on_principal_erased",
            "kubeclaw.on_principal_erased",
        ],
    )
    .await;
    insert_cap(&pool, "other", &["kubeclaw.on_principal_enabled"]).await;
    assert_eq!(enqueue(&pool, u, "erased").await, 3);
    let caps: Vec<String> =
        sqlx::query_scalar("SELECT capability FROM principal_lifecycle_outbox ORDER BY capability")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(caps, vec!["both", "dotted", "slash"]);
}

#[tokio::test]
async fn migration_0047_adds_erased_at_and_a_constrained_outbox() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    let erased: Option<DateTime<Utc>> =
        sqlx::query_scalar(r#"SELECT erased_at FROM "user" WHERE id = $1"#)
            .bind(u)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(erased.is_none(), "erased_at defaults to NULL");
    let bad = sqlx::query(
        "INSERT INTO principal_lifecycle_outbox (event_id, principal, event, capability, occurred_at) \
         VALUES ($1, $2, 'bogus', 'c', now())",
    )
    .bind(Uuid::new_v4())
    .bind(u)
    .execute(&pool)
    .await;
    assert!(bad.is_err(), "the event CHECK rejects an unknown event");
    let eid = Uuid::new_v4();
    for i in 0..2 {
        let r = sqlx::query(
            "INSERT INTO principal_lifecycle_outbox (event_id, principal, event, capability, occurred_at) \
             VALUES ($1, $2, 'disabled', 'c', now())",
        )
        .bind(eid)
        .bind(u)
        .execute(&pool)
        .await;
        assert_eq!(
            r.is_ok(),
            i == 0,
            "UNIQUE (event_id, capability) on attempt {i}"
        );
    }
}

#[tokio::test]
async fn enqueue_writes_one_row_per_declaring_capability_sharing_one_event_id() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "a", &["kubeclaw/on_principal_disabled"]).await;
    insert_cap(
        &pool,
        "b",
        &["kubeclaw/on_turn_pre", "kubeclaw/on_principal_disabled"],
    )
    .await;
    insert_cap(&pool, "c", &["kubeclaw/on_principal_enabled"]).await;
    insert_cap(&pool, "d", &[]).await;
    assert_eq!(enqueue(&pool, u, "disabled").await, 2);
    let rows: Vec<(Uuid, String, String, i32)> = sqlx::query_as(
        "SELECT event_id, capability, event, attempts FROM principal_lifecycle_outbox ORDER BY capability",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, "a");
    assert_eq!(rows[1].1, "b");
    assert_eq!(rows[0].0, rows[1].0, "one event_id per event");
    assert!(rows.iter().all(|r| r.2 == "disabled" && r.3 == 0));
    let stored: Vec<(Uuid, DateTime<Utc>)> =
        sqlx::query_as("SELECT principal, occurred_at FROM principal_lifecycle_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(stored.iter().all(|(p, _)| *p == u));
    let occ = Utc::now() - Duration::hours(1);
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(enqueue_in_tx(&mut tx, u, "disabled", occ).await.unwrap(), 2);
    tx.commit().await.unwrap();
    let got: DateTime<Utc> = sqlx::query_scalar(
        "SELECT occurred_at FROM principal_lifecycle_outbox ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        (got - occ).num_milliseconds().abs() < 5,
        "occurred_at stored as given"
    );
    let before = count(&pool, "SELECT count(*) FROM principal_lifecycle_outbox").await;
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        enqueue_in_tx(&mut tx, u, "disabled", Utc::now())
            .await
            .unwrap(),
        2
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM principal_lifecycle_outbox").await,
        before,
        "a rolled-back enqueue leaves no rows"
    );
    assert_eq!(
        enqueue(&pool, u, "enabled").await,
        1,
        "only `c` declares it"
    );
    assert_eq!(
        enqueue(&pool, u, "erased").await,
        0,
        "nobody declares erased"
    );
    let mut tx = pool.begin().await.unwrap();
    let err = enqueue_in_tx(&mut tx, u, "bogus", Utc::now()).await;
    assert!(
        err.is_err(),
        "an unknown event is refused, not silently dropped"
    );
}

#[tokio::test]
async fn a_later_event_is_held_behind_an_undelivered_earlier_one() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    let other = insert_user(&pool, "u2", None, "active").await;
    insert_cap(
        &pool,
        "a",
        &[
            "kubeclaw/on_principal_disabled",
            "kubeclaw/on_principal_enabled",
        ],
    )
    .await;
    enqueue(&pool, u, "disabled").await;
    enqueue(&pool, u, "enabled").await;
    enqueue(&pool, other, "disabled").await;
    let first = lease_due(&pool, 10, 150).await.unwrap();
    let events: Vec<(&Uuid, &str)> = first
        .iter()
        .map(|r| (&r.principal, r.event.as_str()))
        .collect();
    assert_eq!(
        first.len(),
        2,
        "u's disabled and other's disabled; u's enabled waits: {events:?}"
    );
    assert!(first.iter().all(|r| r.event == "disabled"));
    assert!(
        first.windows(2).all(|w| w[0].id < w[1].id),
        "returned in id order"
    );
    // the earlier row is still undelivered (leased): the later one stays held
    assert!(lease_due(&pool, 10, 150).await.unwrap().is_empty());
    let u_row = first.iter().find(|r| r.principal == u).unwrap();
    assert!(mark_delivered(&pool, u_row.id, u_row.leased_until)
        .await
        .unwrap());
    let (lease, err): (Option<DateTime<Utc>>, Option<String>) = sqlx::query_as(
        "SELECT leased_until, last_error FROM principal_lifecycle_outbox WHERE id = $1",
    )
    .bind(u_row.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (lease, err),
        (None, None),
        "delivered clears lease and last_error"
    );
    let second = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(
        (second[0].principal, second[0].event.as_str()),
        (u, "enabled")
    );
    // a retrying (not delivered) predecessor also holds the successor
    let (pool2, _g2) = test_pool().await;
    let v = insert_user(&pool2, "v", None, "active").await;
    insert_cap(
        &pool2,
        "a",
        &[
            "kubeclaw/on_principal_disabled",
            "kubeclaw/on_principal_enabled",
        ],
    )
    .await;
    enqueue(&pool2, v, "disabled").await;
    enqueue(&pool2, v, "enabled").await;
    let l = lease_due(&pool2, 10, 150).await.unwrap();
    assert!(mark_retry(
        &pool2,
        l[0].id,
        l[0].leased_until,
        1,
        Utc::now() - Duration::seconds(1),
        "http_500"
    )
    .await
    .unwrap());
    let again = lease_due(&pool2, 10, 150).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(
        again[0].event, "disabled",
        "the retried disabled, never the enabled behind it"
    );
}

#[tokio::test]
async fn a_leased_row_is_not_leased_again_until_the_lease_expires() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "a", &["kubeclaw/on_principal_disabled"]).await;
    enqueue(&pool, u, "disabled").await;
    let l1 = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(l1.len(), 1);
    assert!(lease_due(&pool, 10, 150).await.unwrap().is_empty());
    sqlx::query("UPDATE principal_lifecycle_outbox SET leased_until = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let l2 = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(l2.len(), 1, "an expired lease is leasable again");
    assert_ne!(l1[0].leased_until, l2[0].leased_until);
    // not due yet: next_attempt_at in the future
    sqlx::query(
        "UPDATE principal_lifecycle_outbox SET leased_until = NULL, next_attempt_at = now() + interval '1 hour'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(lease_due(&pool, 10, 150).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_concurrent_leasers_never_get_the_same_row() {
    let (pool, _g) = test_pool().await;
    insert_cap(&pool, "a", &["kubeclaw/on_principal_disabled"]).await;
    for i in 0..40 {
        let u = insert_user(&pool, &format!("u{i}"), None, "active").await;
        enqueue(&pool, u, "disabled").await;
    }
    let (p1, p2) = (pool.clone(), pool.clone());
    let ha = tokio::spawn(async move { lease_due(&p1, 20, 150).await });
    let hb = tokio::spawn(async move { lease_due(&p2, 20, 150).await });
    let (a, b) = (ha.await.unwrap().unwrap(), hb.await.unwrap().unwrap());
    let ids_a: std::collections::HashSet<i64> = a.iter().map(|r| r.id).collect();
    let ids_b: std::collections::HashSet<i64> = b.iter().map(|r| r.id).collect();
    assert!(
        ids_a.is_disjoint(&ids_b),
        "a row was leased twice: {ids_a:?} / {ids_b:?}"
    );
    let rest = lease_due(&pool, 40, 150).await.unwrap();
    assert_eq!(
        ids_a.len() + ids_b.len() + rest.len(),
        40,
        "every row is leased exactly once across the three calls"
    );
}

#[tokio::test]
async fn marks_are_conditional_on_the_lease_stamp() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "a", &["kubeclaw/on_principal_disabled"]).await;
    enqueue(&pool, u, "disabled").await;
    let l1 = lease_due(&pool, 10, 150).await.unwrap().remove(0);
    sqlx::query("UPDATE principal_lifecycle_outbox SET leased_until = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let l2 = lease_due(&pool, 10, 150).await.unwrap().remove(0);
    assert_eq!(l1.id, l2.id);
    assert_ne!(
        l1.leased_until, l2.leased_until,
        "stale and fresh lease stamps differ"
    );
    // the first worker's lease is stale: all three marks are dropped
    assert!(!mark_delivered(&pool, l1.id, l1.leased_until).await.unwrap());
    assert!(
        !mark_retry(&pool, l1.id, l1.leased_until, 1, Utc::now(), "x")
            .await
            .unwrap()
    );
    assert!(!mark_gave_up(&pool, l1.id, l1.leased_until, "max_age")
        .await
        .unwrap());
    let (d, g, a): (Option<DateTime<Utc>>, Option<DateTime<Utc>>, i32) = sqlx::query_as(
        "SELECT delivered_at, gave_up_at, attempts FROM principal_lifecycle_outbox WHERE id = $1",
    )
    .bind(l1.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((d, g, a), (None, None, 0), "nothing changed");
    // the current lease: retry sets attempts, next_attempt_at, last_error and releases the lease
    let when = Utc::now() + Duration::seconds(30);
    assert!(
        mark_retry(&pool, l2.id, l2.leased_until, 1, when, "http_500")
            .await
            .unwrap()
    );
    let (a, next, err, lease): (i32, DateTime<Utc>, Option<String>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT attempts, next_attempt_at, last_error, leased_until FROM principal_lifecycle_outbox WHERE id = $1",
    )
    .bind(l2.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((a, err.as_deref(), lease), (1, Some("http_500"), None));
    assert!(
        (next - when).num_milliseconds().abs() < 5,
        "{next} vs {when}"
    );
    // a second mark with the now-released lease is dropped too
    assert!(!mark_delivered(&pool, l2.id, l2.leased_until).await.unwrap());
    // a fresh lease, then give up: terminal, never leased again
    sqlx::query(
        "UPDATE principal_lifecycle_outbox SET next_attempt_at = now() - interval '1 second'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let l3 = lease_due(&pool, 10, 150).await.unwrap().remove(0);
    assert!(mark_gave_up(&pool, l3.id, l3.leased_until, "max_age")
        .await
        .unwrap());
    assert!(lease_due(&pool, 10, 150).await.unwrap().is_empty());
    let (g, err): (Option<DateTime<Utc>>, Option<String>) = sqlx::query_as(
        "SELECT gave_up_at, last_error FROM principal_lifecycle_outbox WHERE id = $1",
    )
    .bind(l3.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(g.is_some());
    assert_eq!(err.as_deref(), Some("max_age"));
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM principal_lifecycle_outbox WHERE delivered_at IS NOT NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn load_capability_manifest_returns_the_named_row_or_none() {
    let (pool, _g) = test_pool().await;
    insert_cap(&pool, "a", &["kubeclaw/on_principal_erased"]).await;
    insert_cap(&pool, "b", &[]).await;
    let a = load_capability_manifest(&pool, "a").await.unwrap().unwrap();
    assert_eq!(a.name, "a");
    assert_eq!(a.hooks, vec!["kubeclaw/on_principal_erased".to_string()]);
    assert_eq!(a.endpoint, "http://a:8080/mcp");
    let all = kubeclaw_store::capability::load_all_capability_manifests(&pool)
        .await
        .unwrap();
    for n in ["a", "b"] {
        let one = load_capability_manifest(&pool, n).await.unwrap().unwrap();
        let m = all.iter().find(|r| r.name == n).unwrap();
        assert_eq!(one.endpoint, m.endpoint);
        assert_eq!(one.hooks, m.hooks);
        assert_eq!(one.user_credentials, m.user_credentials);
        assert_eq!(format!("{:?}", one.uses), format!("{:?}", m.uses));
        assert_eq!(
            format!("{:?}", one.identity_claims),
            format!("{:?}", m.identity_claims)
        );
    }
    assert!(load_capability_manifest(&pool, "missing")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_given_up_predecessor_stops_blocking_its_successor() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(
        &pool,
        "a",
        &[
            "kubeclaw/on_principal_disabled",
            "kubeclaw/on_principal_enabled",
        ],
    )
    .await;
    enqueue(&pool, u, "disabled").await;
    enqueue(&pool, u, "enabled").await;
    let first = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].event, "disabled",
        "enabled is held behind disabled"
    );
    assert!(
        mark_gave_up(&pool, first[0].id, first[0].leased_until, "max_age")
            .await
            .unwrap()
    );
    let next = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(
        next[0].event, "enabled",
        "a given-up predecessor no longer blocks"
    );
}

#[tokio::test]
async fn ordering_is_per_capability_not_per_principal() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    let hooks = [
        "kubeclaw/on_principal_disabled",
        "kubeclaw/on_principal_enabled",
    ];
    insert_cap(&pool, "a", &hooks).await;
    insert_cap(&pool, "b", &hooks).await;
    enqueue(&pool, u, "disabled").await;
    enqueue(&pool, u, "enabled").await;
    let leased = lease_due(&pool, 10, 150).await.unwrap();
    assert_eq!(leased.len(), 2, "both disabled rows, no enabled yet");
    let a_dis = leased.iter().find(|r| r.capability == "a").unwrap();
    assert!(mark_delivered(&pool, a_dis.id, a_dis.leased_until)
        .await
        .unwrap());
    let next = lease_due(&pool, 10, 150).await.unwrap();
    let got: Vec<(&str, &str)> = next
        .iter()
        .map(|r| (r.capability.as_str(), r.event.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![("a", "enabled")],
        "b's enabled stays behind b's disabled"
    );
}

#[tokio::test]
async fn backlog_counts_pending_leased_and_given_up_rows() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    let b = kubeclaw_store::lifecycle_outbox::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, Some(0)));
    for c in ["a", "b", "c"] {
        insert_cap(&pool, c, &["kubeclaw/on_principal_disabled"]).await;
    }
    assert_eq!(enqueue(&pool, u, "disabled").await, 3);
    let b = kubeclaw_store::lifecycle_outbox::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (3, Some(0)));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    // leased rows still count
    let rows = lease_due(&pool, 10, 60).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        kubeclaw_store::lifecycle_outbox::backlog(&pool).await.unwrap().pending,
        3
    );
    assert!(mark_delivered(&pool, rows[0].id, rows[0].leased_until).await.unwrap());
    assert_eq!(
        kubeclaw_store::lifecycle_outbox::backlog(&pool).await.unwrap().pending,
        2
    );
    assert!(mark_gave_up(&pool, rows[1].id, rows[1].leased_until, "boom").await.unwrap());
    let b = kubeclaw_store::lifecycle_outbox::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (1, Some(1)));
}

//! #99: `set_user_status` and `erase_principal_rows` write the lifecycle outbox in their own transaction.

use chrono::{DateTime, Utc};
use kubeclaw_store::principal_erase::{
    erase_principal_rows, PrincipalEraseCounts, PrincipalEraseError,
};
use kubeclaw_store::rbac::{set_user_status, LastActiveAdminLockout, SetUserStatusOutcome};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_user};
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

const ALL: [&str; 3] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
    "kubeclaw/on_principal_erased",
];

async fn rows(pool: &PgPool, who: Uuid) -> Vec<(String, String, Uuid, DateTime<Utc>)> {
    sqlx::query_as(
        "SELECT event, capability, event_id, occurred_at FROM principal_lifecycle_outbox WHERE principal = $1 ORDER BY id",
    )
    .bind(who)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn status_row(pool: &PgPool, who: Uuid) -> (String, DateTime<Utc>, Option<DateTime<Utc>>) {
    sqlx::query_as(r#"SELECT status, status_changed_at, erased_at FROM "user" WHERE id = $1"#)
        .bind(who)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_real_flip_enqueues_one_row_per_declaring_capability_stamped_with_status_changed_at() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "a", &ALL).await;
    insert_cap(&pool, "b", &[ALL[0]]).await;
    insert_cap(&pool, "c", &[ALL[1]]).await;
    insert_cap(&pool, "none", &[]).await;
    assert_eq!(
        set_user_status(&pool, "u1", false).await.unwrap(),
        Some(SetUserStatusOutcome::Changed)
    );
    let r = rows(&pool, u).await;
    assert_eq!(r.len(), 2, "a and b declare disabled: {r:?}");
    assert!(r.iter().all(|x| x.0 == "disabled"));
    assert_eq!(r[0].2, r[1].2, "one event_id");
    let (status, changed_at, _) = status_row(&pool, u).await;
    assert_eq!(status, "disabled");
    assert!(
        r.iter().all(|x| x.3 == changed_at),
        "occurred_at is the stamped status_changed_at"
    );
    assert_eq!(
        set_user_status(&pool, "u1", true).await.unwrap(),
        Some(SetUserStatusOutcome::Changed)
    );
    let r = rows(&pool, u).await;
    let enabled: Vec<_> = r.iter().filter(|x| x.0 == "enabled").collect();
    assert_eq!(enabled.len(), 2, "a and c declare enabled: {r:?}");
}

#[tokio::test]
async fn an_idempotent_repeat_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "u1", None, "active").await;
    insert_cap(&pool, "a", &ALL).await;
    assert_eq!(
        set_user_status(&pool, "u1", true).await.unwrap(),
        Some(SetUserStatusOutcome::Unchanged)
    );
    assert!(rows(&pool, u).await.is_empty(), "enable of an active user");
    set_user_status(&pool, "u1", false).await.unwrap();
    assert_eq!(
        set_user_status(&pool, "u1", false).await.unwrap(),
        Some(SetUserStatusOutcome::Unchanged)
    );
    assert_eq!(rows(&pool, u).await.len(), 1, "only the one real disable");
    assert_eq!(set_user_status(&pool, "nobody", false).await.unwrap(), None);
}

#[tokio::test]
async fn a_rolled_back_lockout_disable_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    let admin = insert_user(&pool, "solo-admin", None, "active").await;
    grant_role_verb(&pool, "user", &admin.to_string(), "admin", "admin:*").await;
    insert_cap(&pool, "a", &ALL).await;
    let err = set_user_status(&pool, "solo-admin", false)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<LastActiveAdminLockout>().is_some(),
        "{err}"
    );
    assert!(
        rows(&pool, admin).await.is_empty(),
        "the refused disable left no event"
    );
    assert_eq!(status_row(&pool, admin).await.0, "active");
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM principal_lifecycle_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, 0);
}

#[tokio::test]
async fn id_order_equals_commit_order_under_concurrent_flips() {
    let (pool, _g) = test_pool().await;
    insert_cap(&pool, "a", &ALL).await;
    for i in 0..12 {
        let name = format!("u{i}");
        let u = insert_user(&pool, &name, None, "active").await;
        let (d, e) = tokio::join!(
            set_user_status(&pool, &name, false),
            set_user_status(&pool, &name, true)
        );
        d.unwrap();
        e.unwrap();
        let (status, _, _) = status_row(&pool, u).await;
        let last = rows(&pool, u)
            .await
            .pop()
            .expect("at least the real disable enqueued");
        let expect = if status == "disabled" {
            "disabled"
        } else {
            "enabled"
        };
        assert_eq!(
            last.0, expect,
            "the highest-id event must describe the final status ({name}, status {status})"
        );
    }
}

/// A disabled human with nothing to erase except the flag itself.
async fn disabled_user(pool: &PgPool, name: &str) -> Uuid {
    insert_user(pool, name, Some("x@example.test"), "disabled").await
}

#[tokio::test]
async fn erase_sets_erased_at_and_enqueues_once_and_a_rerun_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    let actor = insert_user(&pool, "actor", None, "active").await;
    let victim = disabled_user(&pool, "victim").await;
    insert_cap(&pool, "a", &ALL).await;
    insert_cap(&pool, "b", &[ALL[2]]).await;
    insert_cap(&pool, "c", &[ALL[0]]).await;
    let c = erase_principal_rows(&pool, victim, PrincipalId(actor), "admin")
        .await
        .unwrap();
    assert!(
        c.newly_erased && c.audited,
        "the flag counts as erasing something: {c:?}"
    );
    let (_, _, erased_at) = status_row(&pool, victim).await;
    let erased_at = erased_at.expect("erased_at set");
    let r = rows(&pool, victim).await;
    assert_eq!(r.len(), 2, "a and b declare erased: {r:?}");
    assert!(r.iter().all(|x| x.0 == "erased" && x.3 == erased_at));
    assert_eq!(r[0].2, r[1].2);
    let again = erase_principal_rows(&pool, victim, PrincipalId(actor), "admin")
        .await
        .unwrap();
    assert_eq!(
        again,
        PrincipalEraseCounts::default(),
        "a re-run changes nothing and says so"
    );
    assert_eq!(rows(&pool, victim).await.len(), 2, "no second event");
    assert_eq!(
        status_row(&pool, victim).await.2,
        Some(erased_at),
        "erased_at is not moved"
    );
}

#[tokio::test]
async fn a_service_principal_flips_status_but_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    insert_cap(&pool, "a", &ALL).await;
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:rag', 'service', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        set_user_status(&pool, "svc:rag", false).await.unwrap(),
        Some(SetUserStatusOutcome::Changed)
    );
    assert_eq!(status_row(&pool, svc).await.0, "disabled");
    assert_eq!(
        set_user_status(&pool, "svc:rag", true).await.unwrap(),
        Some(SetUserStatusOutcome::Changed)
    );
    assert_eq!(status_row(&pool, svc).await.0, "active");
    assert!(rows(&pool, svc).await.is_empty(), "no events for services");
    // human control: the same flip does enqueue
    let h = insert_user(&pool, "human1", None, "active").await;
    set_user_status(&pool, "human1", false).await.unwrap();
    assert_eq!(rows(&pool, h).await.len(), 1);
}

#[tokio::test]
async fn a_failed_erase_sets_no_erased_at_and_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    let actor = insert_user(&pool, "actor", None, "active").await;
    let active = insert_user(&pool, "still-active", None, "active").await;
    insert_cap(&pool, "a", &ALL).await;
    let r = erase_principal_rows(&pool, active, PrincipalId(actor), "admin").await;
    assert!(matches!(r, Err(PrincipalEraseError::NotDisabled)));
    assert!(status_row(&pool, active).await.2.is_none());
    assert!(rows(&pool, active).await.is_empty());
    // a mid-transaction failure rolls back the flag together with everything else: simulate with a service principal
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:x', 'disabled', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        erase_principal_rows(&pool, svc, PrincipalId(actor), "admin").await,
        Err(PrincipalEraseError::Protected)
    ));
    assert!(status_row(&pool, svc).await.2.is_none());
    assert!(rows(&pool, svc).await.is_empty());
}

#[tokio::test]
async fn enabling_an_erased_user_is_refused_and_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    let actor = insert_user(&pool, "actor", None, "active").await;
    let victim = disabled_user(&pool, "victim").await;
    insert_cap(&pool, "a", &ALL).await;
    erase_principal_rows(&pool, victim, PrincipalId(actor), "admin")
        .await
        .unwrap();
    let before = rows(&pool, victim).await.len();
    let (_, changed_before, _) = status_row(&pool, victim).await;
    assert_eq!(
        set_user_status(&pool, "victim", true).await.unwrap(),
        Some(SetUserStatusOutcome::Erased),
        "checked BEFORE the Unchanged shortcut and the UPDATE"
    );
    let (status, changed_after, _) = status_row(&pool, victim).await;
    assert_eq!(status, "disabled");
    assert_eq!(
        changed_before, changed_after,
        "status_changed_at not touched"
    );
    assert_eq!(rows(&pool, victim).await.len(), before);
    assert_eq!(
        set_user_status(&pool, "victim", false).await.unwrap(),
        Some(SetUserStatusOutcome::Unchanged),
        "disabling an erased user is the idempotent no-op"
    );
    // positive control: a user who was disabled but never erased can be enabled
    let plain = disabled_user(&pool, "plain").await;
    assert_eq!(
        set_user_status(&pool, "plain", true).await.unwrap(),
        Some(SetUserStatusOutcome::Changed)
    );
    assert_eq!(status_row(&pool, plain).await.0, "active");
}

use chrono::{DateTime, Utc};
use kubeclaw_store::rbac::{approve_user, set_user_status, set_user_status_as, ApproveOutcome, SetUserStatusOutcome};
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) { kubeclaw_test_support::fresh_db().await }

async fn insert_cap(pool: &PgPool, name: &str, hooks: &[&str]) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ($1, $2, $3, '{}'::text[], $4)")
        .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(format!("http://{name}:8080/mcp")).bind(&hooks)
        .execute(pool).await.unwrap();
}
const ALL: [&str; 3] = ["kubeclaw/on_principal_disabled", "kubeclaw/on_principal_enabled", "kubeclaw/on_principal_erased"];

async fn events(pool: &PgPool, who: Uuid) -> Vec<(String, DateTime<Utc>)> {
    sqlx::query_as("SELECT event, occurred_at FROM principal_lifecycle_outbox WHERE principal = $1 ORDER BY id")
        .bind(who).fetch_all(pool).await.unwrap()
}
async fn status(pool: &PgPool, who: Uuid) -> (String, DateTime<Utc>) {
    sqlx::query_as(r#"SELECT status, status_changed_at FROM "user" WHERE id = $1"#).bind(who).fetch_one(pool).await.unwrap()
}
async fn audit_for(pool: &PgPool, username: &str) -> Vec<(Option<Uuid>, String, String, String)> {
    sqlx::query_as("SELECT principal, verb, verdict, reason FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(format!("user:{username}")).fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn approve_flips_pending_to_active_enqueues_enabled_and_audits() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "pa", None, "pending").await;
    insert_cap(&pool, "a", &ALL).await;
    let admin = Uuid::new_v4();
    assert_eq!(approve_user(&pool, "pa", Some(admin)).await.unwrap(), Some(ApproveOutcome::Approved));
    let (st, changed) = status(&pool, u).await;
    assert_eq!(st, "active");
    let ev = events(&pool, u).await;
    assert_eq!(ev.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["enabled"]);
    assert_eq!(ev[0].1, changed, "occurred_at is the stamped status_changed_at");
    assert_eq!(audit_for(&pool, "pa").await, vec![(Some(admin), "admin".into(), "allow".into(), "approve".into())]);
}

#[tokio::test]
async fn approve_is_only_from_pending_and_writes_nothing_otherwise() {
    let (pool, _g) = test_pool().await;
    insert_user(&pool, "act", None, "active").await;
    insert_user(&pool, "dis", None, "disabled").await;
    insert_cap(&pool, "a", &ALL).await;
    // Positive control: a real approve DOES produce one audit row and one outbox row, so the zero counts below can fail.
    insert_user(&pool, "ctl", None, "pending").await;
    assert_eq!(approve_user(&pool, "ctl", Some(Uuid::new_v4())).await.unwrap(), Some(ApproveOutcome::Approved));
    let n0: i64 = sqlx::query_scalar("SELECT count(*) FROM principal_lifecycle_outbox").fetch_one(&pool).await.unwrap();
    let a0: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'user:%'").fetch_one(&pool).await.unwrap();
    assert_eq!((n0, a0), (1, 1));
    assert_eq!(approve_user(&pool, "act", Some(Uuid::new_v4())).await.unwrap(), Some(ApproveOutcome::NotPending("active".into())));
    assert_eq!(approve_user(&pool, "dis", Some(Uuid::new_v4())).await.unwrap(), Some(ApproveOutcome::NotPending("disabled".into())));
    assert_eq!(approve_user(&pool, "nobody", None).await.unwrap(), None);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM principal_lifecycle_outbox").fetch_one(&pool).await.unwrap();
    let a: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'user:%'").fetch_one(&pool).await.unwrap();
    assert_eq!((n, a), (1, 1), "the failed approves added nothing beyond the control's rows");
}

#[tokio::test]
async fn enable_on_a_pending_user_is_refused_and_writes_nothing() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "pe", None, "pending").await;
    insert_cap(&pool, "a", &ALL).await;
    assert_eq!(set_user_status_as(&pool, "pe", true, Some(Uuid::new_v4())).await.unwrap(), Some(SetUserStatusOutcome::Pending));
    assert_eq!(status(&pool, u).await.0, "pending");
    assert!(events(&pool, u).await.is_empty());
    assert!(audit_for(&pool, "pe").await.is_empty());
}

/// R13: a reject is a disable of a pending user and does NOT fire on_principal_disabled; a later enable DOES fire enabled.
#[tokio::test]
async fn reject_fires_no_disabled_event_and_a_later_enable_fires_enabled() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "pr", None, "pending").await;
    insert_cap(&pool, "a", &ALL).await;
    let admin = Uuid::new_v4();
    assert_eq!(set_user_status_as(&pool, "pr", false, Some(admin)).await.unwrap(), Some(SetUserStatusOutcome::Rejected));
    assert_eq!(status(&pool, u).await.0, "disabled");
    assert!(events(&pool, u).await.is_empty(), "consumers never saw this user enabled");
    assert_eq!(audit_for(&pool, "pr").await, vec![(Some(admin), "admin".into(), "allow".into(), "disable;from=pending".into())]);
    assert_eq!(set_user_status_as(&pool, "pr", true, Some(admin)).await.unwrap(), Some(SetUserStatusOutcome::Changed));
    assert_eq!(events(&pool, u).await.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["enabled"]);
    // A repeat reject of an already-disabled user is the ordinary Unchanged.
    set_user_status(&pool, "pr", false).await.unwrap();
    assert_eq!(set_user_status(&pool, "pr", false).await.unwrap(), Some(SetUserStatusOutcome::Unchanged));
}

#[tokio::test]
async fn real_flips_audit_with_the_actor_and_unchanged_or_actorless_calls_do_not() {
    let (pool, _g) = test_pool().await;
    insert_user(&pool, "ud", None, "active").await;
    let admin = Uuid::new_v4();
    set_user_status_as(&pool, "ud", false, Some(admin)).await.unwrap();
    set_user_status_as(&pool, "ud", false, Some(admin)).await.unwrap(); // Unchanged
    set_user_status_as(&pool, "ud", true, Some(admin)).await.unwrap();
    set_user_status(&pool, "ud", false).await.unwrap(); // no actor: existing callers keep their behaviour
    let reasons: Vec<String> = audit_for(&pool, "ud").await.into_iter().map(|r| r.3).collect();
    assert_eq!(reasons, ["disable", "enable"]);
}

#[tokio::test]
async fn rejecting_a_pending_user_skips_the_last_admin_guard() {
    let (pool, _g) = test_pool().await;
    let u = insert_user(&pool, "pending-admin", None, "pending").await;
    grant_role_verb(&pool, "user", &u.to_string(), "admin", "admin:*").await; // zero ACTIVE admin:* holders exist
    assert_eq!(set_user_status(&pool, "pending-admin", false).await.unwrap(), Some(SetUserStatusOutcome::Rejected));
}

/// The DB allows a pending service row (`user_status_check` is kind-agnostic, though no current writer creates one);
/// approve/reject still audit it but, like every service flip, announce nothing.
#[tokio::test]
async fn approving_or_rejecting_a_pending_service_principal_audits_but_enqueues_nothing() {
    let (pool, _g) = test_pool().await;
    insert_cap(&pool, "a", &ALL).await;
    for name in ["svc:one", "svc:two"] {
        sqlx::query(r#"INSERT INTO "user" (username, kind, status) VALUES ($1, 'service', 'pending')"#)
            .bind(name).execute(&pool).await.unwrap();
    }
    let admin = Uuid::new_v4();
    assert_eq!(approve_user(&pool, "svc:one", Some(admin)).await.unwrap(), Some(ApproveOutcome::Approved));
    assert_eq!(set_user_status_as(&pool, "svc:two", false, Some(admin)).await.unwrap(), Some(SetUserStatusOutcome::Rejected));
    assert_eq!(audit_for(&pool, "svc:one").await, vec![(Some(admin), "admin".into(), "allow".into(), "approve".into())]);
    assert_eq!(audit_for(&pool, "svc:two").await, vec![(Some(admin), "admin".into(), "allow".into(), "disable;from=pending".into())]);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM principal_lifecycle_outbox").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0);
}

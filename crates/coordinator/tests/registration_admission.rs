//! `registration::admit`: the single coordinator-side admission point for a verified OIDC identity (R1, R14, R15).
use kubeclaw_coordinator::registration::{admit_with, Admission, Limiter};
use kubeclaw_coordinator::OidcClaims;
use kubeclaw_store::registration_policy::{put, RegistrationMode, RegistrationPolicy};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) { kubeclaw_test_support::fresh_db().await }

fn claims(subject: &str) -> OidcClaims {
    OidcClaims {
        issuer: "https://idp.example".into(),
        subject: subject.into(),
        email: Some("a@corp.example".into()),
        groups: vec!["staff".into()],
        email_verified: true,
    }
}

fn limiter() -> Limiter { Limiter::new(Duration::from_secs(60), 1000) }

async fn set(pool: &PgPool, mode: RegistrationMode, groups: &[&str], domains: &[&str]) {
    put(pool, &RegistrationPolicy { mode, allowed_groups: groups.iter().map(|s| s.to_string()).collect(), allowed_email_domains: domains.iter().map(|s| s.to_string()).collect(), pending_max: 1000 }, Uuid::new_v4()).await.unwrap();
}

type Row = (Option<Uuid>, String, String, String, Option<String>);
async fn audit(pool: &PgPool) -> Vec<Row> {
    sqlx::query_as("SELECT principal, resource, verdict, reason, via FROM authz_audit WHERE resource LIKE 'registration:%' ORDER BY id")
        .fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn closed_refuses_audits_once_and_writes_no_user_row() {
    let (pool, _g) = test_pool().await;
    set(&pool, RegistrationMode::Closed, &[], &[]).await;
    let l = limiter();
    assert!(matches!(admit_with(&pool, &claims("s1"), "channel:web", &l).await.unwrap(), Admission::Refused));
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, None, "principal is NULL for a refusal");
    assert_eq!(rows[0].1, "registration:oidc:https://idp.example");
    assert_eq!(rows[0].2, "deny");
    assert_eq!(rows[0].3, "registration_closed;user=oidc:https://idp.example:s1");
    assert_eq!(rows[0].4.as_deref(), Some("channel:web"));
    assert!(!rows[0].3.contains("a@corp.example"), "never the email");
    let n: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username LIKE 'oidc:%'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0);
    // Rate limit: a second attempt inside the window writes no second row ...
    assert!(matches!(admit_with(&pool, &claims("s1"), "channel:web", &l).await.unwrap(), Admission::Refused));
    assert_eq!(audit(&pool).await.len(), 1);
    // ... but a different subject does, ...
    admit_with(&pool, &claims("s2"), "channel:web", &l).await.unwrap();
    assert_eq!(audit(&pool).await.len(), 2);
    // ... and so does the same subject with a DIFFERENT reason once the admin changes policy (the key includes the code).
    set(&pool, RegistrationMode::Open, &["admins"], &[]).await;
    admit_with(&pool, &claims("s1"), "channel:web", &l).await.unwrap();
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 3);
    assert!(rows[2].3.starts_with("group_mismatch;user=oidc:https://idp.example:s1"));
    // ... and the same subject and reason through a different `via` is not suppressed either.
    admit_with(&pool, &claims("s1"), "admin_login", &l).await.unwrap();
    assert_eq!(audit(&pool).await.len(), 4);
}

/// A resolved principal whose status is none of the three known values is refused AND audited (`user_status_unknown`).
#[tokio::test]
async fn an_unknown_status_is_refused_and_audited() {
    let (pool, _g) = test_pool().await;
    let Admission::Admitted(p) = admit_with(&pool, &claims("u1"), "channel:web", &limiter()).await.unwrap() else { panic!() };
    sqlx::query(r#"ALTER TABLE "user" DROP CONSTRAINT user_status_check"#).execute(&pool).await.unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'weird' WHERE id = $1"#).bind(p.0).execute(&pool).await.unwrap();
    assert!(matches!(admit_with(&pool, &claims("u1"), "channel:web", &limiter()).await.unwrap(), Admission::Refused));
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0, rows[0].2.as_str()), (Some(p.0), "deny"));
    assert!(rows[0].3.starts_with("user_status_unknown;user=oidc:https://idp.example:u1"));
}

/// A failed audit insert must release the limiter slot, so the next attempt (inside the window) writes the row.
#[tokio::test]
async fn a_failed_audit_insert_does_not_burn_the_limiter_slot() {
    let (pool, _g) = test_pool().await;
    set(&pool, RegistrationMode::Closed, &[], &[]).await;
    let l = limiter();
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_off").execute(&pool).await.unwrap();
    assert!(matches!(admit_with(&pool, &claims("f1"), "channel:web", &l).await.unwrap(), Admission::Refused));
    sqlx::query("ALTER TABLE authz_audit_off RENAME TO authz_audit").execute(&pool).await.unwrap();
    assert!(audit(&pool).await.is_empty(), "the failed insert wrote nothing");
    assert!(matches!(admit_with(&pool, &claims("f1"), "channel:web", &l).await.unwrap(), Admission::Refused));
    assert_eq!(audit(&pool).await.len(), 1, "the retry inside the window was not rate-limited away");
}

#[tokio::test]
async fn open_admits_and_writes_no_registration_audit_row() {
    let (pool, _g) = test_pool().await;
    let Admission::Admitted(p) = admit_with(&pool, &claims("s3"), "admin_login", &limiter()).await.unwrap() else { panic!("open must admit") };
    assert!(audit(&pool).await.is_empty(), "a normal sign-in is not a registration event");
    // Existing + active stays admitted under closed (R2).
    set(&pool, RegistrationMode::Closed, &[], &[]).await;
    assert!(matches!(admit_with(&pool, &claims("s3"), "admin_login", &limiter()).await.unwrap(), Admission::Admitted(q) if q == p));
}

#[tokio::test]
async fn approval_holds_audits_allow_with_the_user_id_then_refuses_as_user_pending() {
    let (pool, _g) = test_pool().await;
    set(&pool, RegistrationMode::Approval, &[], &[]).await;
    let l = limiter();
    assert!(matches!(admit_with(&pool, &claims("s4"), "channel:web", &l).await.unwrap(), Admission::Refused));
    let uid: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'oidc:https://idp.example:s4'"#).fetch_one(&pool).await.unwrap();
    let st: String = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#).bind(uid).fetch_one(&pool).await.unwrap();
    assert_eq!(st, "pending");
    let rows = audit(&pool).await;
    assert_eq!((rows[0].0, rows[0].2.as_str()), (Some(uid), "allow"));
    assert!(rows[0].3.starts_with("registration_pending;user="));
    // Second sign-in while still pending: refused, audited as user_pending (a different code, so the limiter does not hide it).
    assert!(matches!(admit_with(&pool, &claims("s4"), "channel:web", &l).await.unwrap(), Admission::Refused));
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[1].0, rows[1].2.as_str()), (Some(uid), "deny"));
    assert!(rows[1].3.starts_with("user_pending;"));
    // Approval (status flip) lets the next sign-in through with no new audit row.
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#).bind(uid).execute(&pool).await.unwrap();
    assert!(matches!(admit_with(&pool, &claims("s4"), "channel:web", &l).await.unwrap(), Admission::Admitted(_)));
    assert_eq!(audit(&pool).await.len(), 2);
}

#[tokio::test]
async fn a_disabled_user_including_an_erased_tombstone_is_refused_as_user_disabled() {
    let (pool, _g) = test_pool().await;
    let Admission::Admitted(p) = admit_with(&pool, &claims("s5"), "channel:web", &limiter()).await.unwrap() else { panic!() };
    sqlx::query(r#"UPDATE "user" SET status = 'disabled', erased_at = now() WHERE id = $1"#).bind(p.0).execute(&pool).await.unwrap();
    assert!(matches!(admit_with(&pool, &claims("s5"), "channel:web", &limiter()).await.unwrap(), Admission::Refused));
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0, rows[0].2.as_str()), (Some(p.0), "deny"));
    assert!(rows[0].3.starts_with("user_disabled;"));
}

#[tokio::test]
async fn every_gate_reason_is_audited_with_its_own_code() {
    let (pool, _g) = test_pool().await;
    let l = limiter();
    set(&pool, RegistrationMode::Open, &["admins"], &[]).await;
    admit_with(&pool, &claims("g1"), "admin_login", &l).await.unwrap();
    set(&pool, RegistrationMode::Open, &[], &["other.example"]).await;
    admit_with(&pool, &claims("g2"), "admin_login", &l).await.unwrap();
    let mut unverified = claims("g3");
    unverified.email_verified = false;
    set(&pool, RegistrationMode::Open, &[], &["corp.example"]).await;
    admit_with(&pool, &unverified, "admin_login", &l).await.unwrap();
    let codes: Vec<String> = audit(&pool).await.into_iter().map(|r| r.3.split(';').next().unwrap().to_string()).collect();
    assert_eq!(codes, ["group_mismatch", "domain_mismatch", "email_unverified"]);
}

/// Review Focus 1: hostile subjects cannot break the audit write or forge fields.
#[tokio::test]
async fn a_hostile_subject_is_scrubbed_bounded_and_cannot_break_the_audit_write() {
    let (pool, _g) = test_pool().await;
    set(&pool, RegistrationMode::Closed, &[], &[]).await;
    let l = limiter();
    for subject in ["line1\nline2;user=forged\u{0}nul".to_string(), "x".repeat(10_000)] {
        assert!(matches!(admit_with(&pool, &claims(&subject), "channel:web", &l).await.unwrap(), Admission::Refused));
    }
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 2, "both attempts were audited despite NUL / length");
    assert!(rows.iter().all(|r| !r.3.chars().any(|c| c.is_control())));
    assert!(rows.iter().all(|r| r.3.chars().count() <= 512));
    assert!(rows[0].3.starts_with("registration_closed;user=oidc:https://idp.example:line1_line2;user=forged_nul"));
}

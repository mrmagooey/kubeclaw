//! The registration policy on the never-seen branch of `resolve_or_provision_oidc` (R1-R4, R10, R20, R21).

use kubeclaw_store::identity::{
    resolve_or_provision_oidc, ProvisionOutcome, ProvisionedAs, VerifiedOidcIdentity,
};
use kubeclaw_store::registration_policy::{put, RefusalReason, RegistrationMode, RegistrationPolicy};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

async fn pool_16() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(16)).await
}

fn ident(subject: &str) -> VerifiedOidcIdentity {
    VerifiedOidcIdentity {
        issuer: "https://idp".into(),
        subject: subject.into(),
        email: Some(format!("{subject}@corp.example")),
        groups: vec!["staff".into()],
        email_verified: true,
    }
}

async fn set(pool: &PgPool, mode: RegistrationMode, groups: &[&str], domains: &[&str], max: i32) {
    put(
        pool,
        &RegistrationPolicy {
            mode,
            allowed_groups: groups.iter().map(|s| s.to_string()).collect(),
            allowed_email_domains: domains.iter().map(|s| s.to_string()).collect(),
            pending_max: max,
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
}

/// The query every absence assertion uses. `oidc_rows` is proven able to see rows by the positive control in each test.
async fn oidc_rows(pool: &PgPool) -> (i64, i64) {
    let users: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username LIKE 'oidc:%'"#)
        .fetch_one(pool)
        .await
        .unwrap();
    let ids: i64 = sqlx::query_scalar("SELECT count(*) FROM identity WHERE provider LIKE 'oidc:%'")
        .fetch_one(pool)
        .await
        .unwrap();
    (users, ids)
}

async fn status_of(pool: &PgPool, p: kubeclaw_store::PrincipalId) -> String {
    sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(p.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn open_mode_provisions_an_active_user_exactly_as_before() {
    let (pool, _g) = pool_16().await;
    let out = resolve_or_provision_oidc(&pool, &ident("a")).await.unwrap();
    let ProvisionOutcome::Resolved(p, ProvisionedAs::NewActive) = out else { panic!("{out:?}") };
    assert_eq!(status_of(&pool, p).await, "active");
    let again = resolve_or_provision_oidc(&pool, &ident("a")).await.unwrap();
    assert_eq!(again, ProvisionOutcome::Resolved(p, ProvisionedAs::Existing));
}

#[tokio::test]
async fn closed_mode_refuses_and_writes_no_row_then_open_mode_proves_the_query_sees_rows() {
    let (pool, _g) = pool_16().await;
    set(&pool, RegistrationMode::Closed, &[], &[], 1000).await;
    let out = resolve_or_provision_oidc(&pool, &ident("b")).await.unwrap();
    assert_eq!(out, ProvisionOutcome::Refused(RefusalReason::RegistrationClosed));
    assert_eq!(oidc_rows(&pool).await, (0, 0), "a refusal must write nothing");

    set(&pool, RegistrationMode::Open, &[], &[], 1000).await;
    resolve_or_provision_oidc(&pool, &ident("b")).await.unwrap();
    assert_eq!(oidc_rows(&pool).await, (1, 1), "positive control: the same query sees a provisioned user");
}

#[tokio::test]
async fn an_existing_user_is_never_re_evaluated() {
    let (pool, _g) = pool_16().await;
    let ProvisionOutcome::Resolved(p, _) = resolve_or_provision_oidc(&pool, &ident("c")).await.unwrap() else { panic!() };
    // Close registration AND set a gate this user could not pass.
    set(&pool, RegistrationMode::Closed, &["admins"], &["other.example"], 1).await;
    assert_eq!(
        resolve_or_provision_oidc(&pool, &ident("c")).await.unwrap(),
        ProvisionOutcome::Resolved(p, ProvisionedAs::Existing)
    );
}

#[tokio::test]
async fn approval_mode_provisions_a_pending_user_with_created_at_and_zero_grants() {
    let (pool, _g) = pool_16().await;
    set(&pool, RegistrationMode::Approval, &[], &[], 1000).await;
    let out = resolve_or_provision_oidc(&pool, &ident("d")).await.unwrap();
    let ProvisionOutcome::Resolved(p, ProvisionedAs::NewPending) = out else { panic!("{out:?}") };
    assert_eq!(status_of(&pool, p).await, "pending");
    let created: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar(r#"SELECT created_at FROM "user" WHERE id = $1"#).bind(p.0).fetch_one(&pool).await.unwrap();
    assert!(created.is_some());
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(p.0.to_string()).fetch_one(&pool).await.unwrap();
    assert_eq!(grants, 0);
    // Resolving it again is Existing (the CALLER, not this layer, refuses a pending user).
    assert_eq!(
        resolve_or_provision_oidc(&pool, &ident("d")).await.unwrap(),
        ProvisionOutcome::Resolved(p, ProvisionedAs::Existing)
    );
}

#[tokio::test]
async fn the_gate_refuses_in_every_mode_and_writes_nothing() {
    let (pool, _g) = pool_16().await;
    for mode in [RegistrationMode::Open, RegistrationMode::Closed, RegistrationMode::Approval] {
        set(&pool, mode, &["admins"], &[], 1000).await; // ident() holds only "staff"
        let out = resolve_or_provision_oidc(&pool, &ident("g")).await.unwrap();
        assert_eq!(out, ProvisionOutcome::Refused(RefusalReason::GroupMismatch), "{mode:?}");
    }
    set(&pool, RegistrationMode::Open, &[], &["other.example"], 1000).await;
    assert_eq!(
        resolve_or_provision_oidc(&pool, &ident("g")).await.unwrap(),
        ProvisionOutcome::Refused(RefusalReason::DomainMismatch)
    );
    let mut unverified = ident("g");
    unverified.email_verified = false;
    set(&pool, RegistrationMode::Open, &[], &["corp.example"], 1000).await;
    assert_eq!(
        resolve_or_provision_oidc(&pool, &unverified).await.unwrap(),
        ProvisionOutcome::Refused(RefusalReason::EmailUnverified)
    );
    assert_eq!(oidc_rows(&pool).await, (0, 0));
    // Positive control: the matching identity gets through the same gate.
    assert!(matches!(
        resolve_or_provision_oidc(&pool, &ident("g")).await.unwrap(),
        ProvisionOutcome::Resolved(_, ProvisionedAs::NewActive)
    ));
    assert_eq!(oidc_rows(&pool).await, (1, 1));
}

#[tokio::test]
async fn a_missing_policy_row_fails_closed_and_writes_nothing() {
    let (pool, _g) = pool_16().await;
    sqlx::query("DELETE FROM registration_policy").execute(&pool).await.unwrap();
    assert!(resolve_or_provision_oidc(&pool, &ident("m")).await.is_err());
    assert_eq!(oidc_rows(&pool).await, (0, 0));
}

#[tokio::test]
async fn concurrent_distinct_subjects_never_exceed_the_pending_cap_and_a_rejected_row_frees_a_slot() {
    let (pool, _g) = pool_16().await;
    set(&pool, RegistrationMode::Approval, &[], &[], 3).await;
    let mut set_ = tokio::task::JoinSet::new();
    for i in 0..10 {
        let pool = pool.clone();
        set_.spawn(async move { resolve_or_provision_oidc(&pool, &ident(&format!("cap-{i}"))).await.unwrap() });
    }
    let mut pending = vec![];
    let mut refused = 0;
    while let Some(r) = set_.join_next().await {
        match r.unwrap() {
            ProvisionOutcome::Resolved(p, ProvisionedAs::NewPending) => pending.push(p),
            ProvisionOutcome::Refused(RefusalReason::PendingCap) => refused += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((pending.len(), refused), (3, 7));
    let n: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE status = 'pending'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 3, "the cap is a hard bound under concurrency");

    // At the cap a fresh subject is refused; rejecting (disabling) one pending row frees a slot.
    assert_eq!(
        resolve_or_provision_oidc(&pool, &ident("late")).await.unwrap(),
        ProvisionOutcome::Refused(RefusalReason::PendingCap)
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(pending[0].0).execute(&pool).await.unwrap();
    assert!(matches!(
        resolve_or_provision_oidc(&pool, &ident("late")).await.unwrap(),
        ProvisionOutcome::Resolved(_, ProvisionedAs::NewPending)
    ));
}

/// Review Focus 3: at pending_max = 1 the loser of a same-subject race must resolve to the winner's pending row,
/// NOT be refused as `pending_cap` for a subject that already exists.
#[tokio::test]
async fn a_same_subject_race_at_the_cap_resolves_both_to_the_one_pending_row() {
    let (pool, _g) = pool_16().await;
    set(&pool, RegistrationMode::Approval, &[], &[], 1).await;
    for round in 0..20 {
        let subject = format!("race-{round}");
        let id = ident(&subject);
        let (a, b) = tokio::join!(
            resolve_or_provision_oidc(&pool, &id),
            resolve_or_provision_oidc(&pool, &id),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        let (pa, pb) = (a.principal().unwrap_or_else(|| panic!("round {round}: {a:?}")), b.principal().unwrap_or_else(|| panic!("round {round}: {b:?}")));
        assert_eq!(pa, pb, "round {round}");
        let mut how: Vec<ProvisionedAs> = [a, b].iter().map(|o| match o { ProvisionOutcome::Resolved(_, h) => *h, _ => unreachable!() }).collect();
        how.sort_by_key(|h| format!("{h:?}"));
        assert_eq!(how, vec![ProvisionedAs::Existing, ProvisionedAs::NewPending], "round {round}");
        let rows: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username = $1"#)
            .bind(format!("oidc:https://idp:{subject}")).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1, "round {round}");
        // Free the single slot for the next round.
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE status = 'pending'"#).execute(&pool).await.unwrap();
    }
}

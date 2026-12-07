//! The dry run (`PolicyEngine::evaluate`) and the real `authorize` share one decision (`SqlPolicyEngine::decide`): over a matrix of
//! cases they agree on the verdict, the reason text and the outcome code; the dry run writes no `authz_audit` row and `authorize` writes
//! exactly one; the `DryRun` adapter's `authorize` is the dry run.

use kubeclaw_policy::{
    AuthzRequest, Decision, DryRun, Outcome, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb,
};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
use sqlx::PgPool;
use uuid::Uuid;

async fn user(pool: &PgPool, name: &str, status: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, $3)"#)
        .bind(id)
        .bind(name)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    PrincipalId(id)
}

async fn role(pool: &PgPool, name: &str, perms: &[(&str, &str)]) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    for (verb, resource) in perms {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(verb)
            .bind(resource)
            .execute(pool)
            .await
            .unwrap();
    }
    id
}

async fn bind(pool: &PgPool, role: Uuid, kind: &str, subject: &str) {
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role)
        .bind(kind)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
}

async fn channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id)
        .bind(&ty)
        .execute(pool)
        .await
        .unwrap();
}

async fn audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn req(p: PrincipalId, verb: Verb, resource: &str, channel: Option<&str>) -> AuthzRequest {
    AuthzRequest {
        principal: p,
        verb,
        resource: ResourceRef(resource.to_string()),
        channel: channel.map(|c| ChannelInstanceId(c.to_string())),
        via: None,
        rationale: None,
        agent_run: None,
    }
}

#[tokio::test]
async fn dry_run_and_authorize_agree_on_a_matrix_and_the_dry_run_writes_nothing() {
    let (pool, _db) = kubeclaw_test_support::fresh_db().await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let direct = user(&pool, "direct", "active").await;
    let grouped = user(&pool, "grouped", "active").await;
    let wild = user(&pool, "wild", "active").await;
    let disabled = user(&pool, "off", "disabled").await;
    let root = user(&pool, "root", "active").await;
    let nobody = user(&pool, "nobody", "active").await;

    let r = role(&pool, "tools-x", &[("invoke", "tool:x")]).await;
    bind(&pool, r, "user", &direct.0.to_string()).await;
    let g = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "group" (id, name) VALUES ($1, 'ops')"#)
        .bind(g)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(g)
        .bind(grouped.0)
        .execute(&pool)
        .await
        .unwrap();
    let gr = role(
        &pool,
        "group-role",
        &[("invoke", "tool:g"), ("admin", "admin:users")],
    )
    .await;
    bind(&pool, gr, "group", &g.to_string()).await;
    let wr = role(
        &pool,
        "wild-role",
        &[("invoke", "tool:*"), ("invoke", "capability:c")],
    )
    .await;
    bind(&pool, wr, "user", &wild.0.to_string()).await;
    let dr = role(&pool, "off-role", &[("invoke", "tool:x")]).await;
    bind(&pool, dr, "user", &disabled.0.to_string()).await;
    let sr = role(&pool, "super", &[("admin", "admin:*")]).await;
    bind(&pool, sr, "user", &root.0.to_string()).await;

    // Channels: a verified one whose ceiling allows tool:x only, one with an empty ceiling, one unverified wide ceiling.
    channel(&pool, "ch-verified", "oidc_jwt").await;
    let cr = role(
        &pool,
        "ceil-x",
        &[("invoke", "tool:x"), ("read", "admin:users")],
    )
    .await;
    bind(&pool, cr, "channel_instance", "ch-verified").await;
    channel(&pool, "ch-empty", "oidc_jwt").await;
    channel(&pool, "ch-unverified", "none").await;
    let wide = role(&pool, "wide", &[("invoke", "tool:*")]).await;
    bind(&pool, wide, "channel_instance", "ch-unverified").await;

    let cases: Vec<(PrincipalId, Verb, &str, Option<&str>, Outcome)> = vec![
        (direct, Verb::Invoke, "tool:x", None, Outcome::Allowed),
        (direct, Verb::Invoke, "tool:y", None, Outcome::NoGrant),
        (direct, Verb::Read, "tool:x", None, Outcome::NoGrant),
        (grouped, Verb::Invoke, "tool:g", None, Outcome::Allowed),
        (grouped, Verb::Read, "admin:users", None, Outcome::Allowed), // the hierarchy: admin implies read
        (grouped, Verb::Admin, "admin:users", None, Outcome::Allowed),
        (grouped, Verb::Admin, "admin:roles", None, Outcome::NoGrant),
        (wild, Verb::Invoke, "tool:anything", None, Outcome::Allowed),
        (
            wild,
            Verb::Invoke,
            "capability:c/tool",
            None,
            Outcome::Allowed,
        ), // capability covers its tools
        (wild, Verb::Invoke, "credential:k", None, Outcome::NoGrant), // a wildcard never crosses kinds
        (
            disabled,
            Verb::Invoke,
            "tool:x",
            None,
            Outcome::UserInactive,
        ),
        (
            disabled,
            Verb::Invoke,
            "tool:x",
            Some("ch-verified"),
            Outcome::UserInactive,
        ),
        (root, Verb::Admin, "admin:roles", None, Outcome::Allowed),
        (root, Verb::Read, "admin:audit", None, Outcome::Allowed),
        (root, Verb::Invoke, "tool:x", None, Outcome::NoGrant), // the superuser grant is not an invoke grant
        (nobody, Verb::Invoke, "tool:x", None, Outcome::NoGrant),
        (
            direct,
            Verb::Invoke,
            "tool:x",
            Some("ch-verified"),
            Outcome::Allowed,
        ),
        (
            wild,
            Verb::Invoke,
            "tool:y",
            Some("ch-verified"),
            Outcome::CeilingDenied,
        ),
        (
            wild,
            Verb::Invoke,
            "tool:x",
            Some("ch-empty"),
            Outcome::CeilingDenied,
        ),
        (
            direct,
            Verb::Invoke,
            "tool:y",
            Some("ch-verified"),
            Outcome::NoGrant,
        ),
        (
            wild,
            Verb::Invoke,
            "tool:x",
            Some("ch-unverified"),
            Outcome::CapDenied,
        ), // the cap role is empty
        (
            direct,
            Verb::Invoke,
            "tool:x",
            Some("ch-missing"),
            Outcome::CeilingDenied,
        ), // an unknown channel has an empty ceiling
    ];
    let dry = DryRun(&engine);
    for (principal, verb, resource, channel, expected) in cases {
        let request = req(principal, verb, resource, channel);
        let before = audit_rows(&pool).await;
        let evaluated = engine.evaluate(&request).await.unwrap();
        assert_eq!(
            audit_rows(&pool).await,
            before,
            "the dry run writes no audit row: {resource} {channel:?}"
        );
        let adapted = dry.authorize(&request).await.unwrap();
        assert_eq!(
            audit_rows(&pool).await,
            before,
            "the adapter writes no audit row"
        );
        let real = engine.authorize(&request).await.unwrap();
        assert_eq!(
            audit_rows(&pool).await,
            before + 1,
            "authorize writes exactly one row"
        );
        assert_eq!(evaluated.decision, real, "{resource} {channel:?} {verb:?}");
        assert_eq!(adapted, real);
        assert_eq!(
            evaluated.outcome, expected,
            "{resource} {channel:?} {verb:?}"
        );
        assert_eq!(
            evaluated.principal_active,
            expected != Outcome::UserInactive
        );
        // The audit row carries the reason the evaluation named (for a deny).
        let (verdict, reason): (String, String) =
            sqlx::query_as("SELECT verdict, reason FROM authz_audit ORDER BY id DESC LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        match &real {
            Decision::Allow => assert_eq!(verdict, "allow"),
            Decision::Deny { reason: r } => assert_eq!((verdict.as_str(), &reason), ("deny", r)),
        }
        // A covering grant is named exactly when the user holds one.
        let covered = matches!(
            expected,
            Outcome::Allowed | Outcome::CeilingDenied | Outcome::CapDenied
        );
        assert_eq!(
            evaluated.matched.is_some(),
            covered,
            "{resource} {channel:?}"
        );
        assert_eq!(
            evaluated.ceiling.is_some(),
            channel.is_some() && evaluated.principal_active
        );
    }
}

#[tokio::test]
async fn the_ceiling_report_is_the_intersection_authorize_uses() {
    let (pool, _db) = kubeclaw_test_support::fresh_db().await;
    let engine = SqlPolicyEngine::new(pool.clone());
    channel(&pool, "ch-un", "none").await;
    let wide = role(&pool, "wide", &[("invoke", "tool:*")]).await;
    bind(&pool, wide, "channel_instance", "ch-un").await;
    let report = engine
        .channel_ceiling(&ChannelInstanceId("ch-un".into()))
        .await
        .unwrap();
    assert_eq!(report.raw.0.len(), 1);
    assert!(
        report.capped.0.is_empty(),
        "the unverified cap role is empty by default"
    );
    assert_eq!(report.cap_role.as_deref(), Some("unverified-ceiling"));
    channel(&pool, "ch-ok", "oidc_jwt").await;
    bind(&pool, wide, "channel_instance", "ch-ok").await;
    let report = engine
        .channel_ceiling(&ChannelInstanceId("ch-ok".into()))
        .await
        .unwrap();
    assert_eq!((report.raw.clone(), report.cap_role), (report.capped, None));
}

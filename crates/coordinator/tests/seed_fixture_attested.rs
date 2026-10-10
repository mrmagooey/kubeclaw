//! `kubeclaw-coordinator seed-e2e-fixture --verification adapter_attested` (Ruling 9), driven through the REAL binary.
use std::process::Command;

async fn seed(
    url: &str,
    ty: &str,
    verification: Option<&str>,
    grant: &str,
) -> std::process::Output {
    let (url, ty, grant) = (url.to_string(), ty.to_string(), grant.to_string());
    let verification = verification.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"));
        c.env("KUBECLAW_ALLOW_SEED_FIXTURE", "1").args([
            "seed-e2e-fixture",
            "--database-url",
            &url,
            "--channel-instance-id",
            &format!("seed-{ty}"),
            "--channel-type",
            &ty,
            "--principal-username",
            &format!("seed-user-{ty}"),
            "--grant",
            &grant,
        ]);
        if let Some(v) = &verification {
            c.args(["--verification", v]);
        }
        c.output().expect("spawn seed-e2e-fixture")
    })
    .await
    .unwrap()
}

async fn ceiling_has(pool: &sqlx::PgPool, role: &str, resource: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM role_permission rp JOIN role r ON r.id = rp.role_id WHERE r.name = $1 AND rp.resource = $2)",
    ).bind(role).bind(resource).fetch_one(pool).await.unwrap()
}

async fn scheme(pool: &sqlx::PgPool, ty: &str) -> String {
    sqlx::query_scalar("SELECT verification FROM channel_manifest WHERE type = $1")
        .bind(ty)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_attested_seed_widens_attested_ceiling_only_and_the_default_seed_widens_unverified_only()
{
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let out = seed(&url, "devatt", Some("adapter_attested"), "capability:echo").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    assert_eq!(scheme(&pool, "devatt").await, "adapter_attested");
    assert!(ceiling_has(&pool, "attested-ceiling", "capability:echo").await);
    assert!(
        !ceiling_has(&pool, "unverified-ceiling", "capability:echo").await,
        "the sibling cap must not be widened"
    );
    // Positive control: the default seed (no flag) of ANOTHER type widens the OTHER role.
    let out = seed(&url, "devnone", None, "capability:other").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(scheme(&pool, "devnone").await, "none");
    assert!(ceiling_has(&pool, "unverified-ceiling", "capability:other").await);
    assert!(!ceiling_has(&pool, "attested-ceiling", "capability:other").await);
}

/// Ruling 9 / D7: WITHOUT the flag a pre-existing manifest of another scheme is left alone (the web/matrix/signed e2e seeds depend on it);
/// WITH the flag it is rewritten.
#[tokio::test]
async fn only_an_explicit_verification_flag_rewrites_an_existing_manifest() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('devpre', $1, 'brokered', 'oidc_jwt', '{}'::jsonb)")
        .bind(format!("registry.example/c@sha256:{}", "0".repeat(64))).execute(&pool).await.unwrap();
    let out = seed(&url, "devpre", None, "capability:x").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        scheme(&pool, "devpre").await,
        "oidc_jwt",
        "no flag: the pre-inserted scheme survives"
    );
    let out = seed(&url, "devpre", Some("adapter_attested"), "capability:x").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        scheme(&pool, "devpre").await,
        "adapter_attested",
        "control: the explicit flag rewrites it"
    );
}

#[tokio::test]
async fn an_unknown_verification_value_is_refused_for_that_reason_and_writes_nothing() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let out = seed(&url, "devbad", Some("telepathy"), "capability:echo").await;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--verification") && stderr.contains("telepathy"),
        "must fail BECAUSE of the flag, not for another reason: {stderr}"
    );
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_manifest WHERE type = 'devbad'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Control: the same invocation with a valid value succeeds and writes the row.
    let out = seed(&url, "devbad", Some("adapter_attested"), "capability:echo").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(scheme(&pool, "devbad").await, "adapter_attested");
}

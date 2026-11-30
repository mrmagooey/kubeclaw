//! `kubeclaw_store::fixture::seed_e2e_fixture` (the `seed-e2e-fixture` subcommand's transaction): a re-seed of the same
//! channel instance and principal replaces the per-run rows and leaves exactly one copy of each.
use kubeclaw_store::fixture::{seed_e2e_fixture, FixtureCapability, FixtureTool, SeedFixture};
use sqlx::PgPool;

fn fixture<'a>(credential: &'a str, needs_workspace: bool) -> SeedFixture<'a> {
    SeedFixture {
        channel_instance_id: "fx-ci",
        channel_type: "fx-type",
        principal_username: "fx-user",
        credential,
        rewrite_verification: false,
        verification: "none",
        ceiling_role: "unverified-ceiling",
        tools: vec![FixtureTool {
            name: "fx_tool".into(),
            image: format!("registry.example/fx@sha256:{}", "0".repeat(64)),
            credentials: vec!["fx-cred".into()],
            resources_json: "{}".into(),
            needs_workspace,
            uses: serde_json::json!([]),
            identity_claims: None,
            background_deadline_seconds: None,
        }],
        tool_grants: vec!["tool:fx_tool".into(), "credential:fx-cred".into()],
        capabilities: vec![FixtureCapability {
            name: "fx_cap".into(),
            endpoint: "http://fx-cap:8080/mcp".into(),
            hooks: vec![],
            uses: serde_json::json!([]),
            identity_claims: None,
            approval_tools: serde_json::json!([]),
        }],
        grants: vec!["capability:fx_cap".into()],
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn ceiling_grants(pool: &PgPool) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = sqlx::query_as(
        "SELECT rp.verb, rp.resource FROM role_permission rp JOIN role_binding rb ON rb.role_id = rp.role_id \
         WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = 'fx-ci'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    v.sort();
    v
}

#[tokio::test]
async fn seeding_twice_replaces_the_per_run_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let first = seed_e2e_fixture(&pool, &fixture("cred-one", true))
        .await
        .unwrap();
    let second = seed_e2e_fixture(&pool, &fixture("cred-two", false))
        .await
        .unwrap();
    assert_ne!(first, second, "the user row is recreated");

    assert_eq!(
        count(
            &pool,
            r#"SELECT count(*) FROM "user" WHERE username = 'fx-user'"#
        )
        .await,
        1
    );
    let (id, status): (uuid::Uuid, String) =
        sqlx::query_as(r#"SELECT id, status FROM "user" WHERE username = 'fx-user'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((id, status.as_str()), (second, "active"));
    let identity: uuid::Uuid = sqlx::query_scalar(
        "SELECT user_id FROM identity WHERE provider = 'channel:fx-ci' AND subject = 'e2e-user'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(identity, second);

    // The instance carries the latest credential, hashed.
    let cred: Option<String> =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'fx-ci'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        cred,
        Some(kubeclaw_store::registry::hash_credential("cred-two"))
    );
    let verification: String =
        sqlx::query_scalar("SELECT verification FROM channel_manifest WHERE type = 'fx-type'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(verification, "none");

    // The tool upsert applies this run's needs_workspace; one capability row.
    let (needs_workspace, credentials): (bool, Vec<String>) = sqlx::query_as(
        "SELECT needs_workspace, credentials FROM tool_manifest WHERE name = 'fx_tool'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!needs_workspace);
    assert_eq!(credentials, ["fx-cred"]);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM capability_manifest WHERE name = 'fx_cap'"
        )
        .await,
        1
    );

    // The first run's roles are gone: exactly one role per grant, bound to both the user and the channel.
    let want: Vec<(String, String)> = ["capability:fx_cap", "credential:fx-cred", "tool:fx_tool"]
        .iter()
        .map(|r| ("invoke".to_string(), r.to_string()))
        .collect();
    assert_eq!(ceiling_grants(&pool).await, want);
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = '{second}'")
        )
        .await,
        3
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM role WHERE name LIKE 'e2e-fixture-%'"
        )
        .await,
        3
    );
    // The cap role is widened once per resource, not once per run.
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM role_permission rp JOIN role r ON r.id = rp.role_id \
             WHERE r.name = 'unverified-ceiling' AND rp.resource IN ('capability:fx_cap', 'credential:fx-cred', 'tool:fx_tool')"
        )
        .await,
        3
    );
}

#[tokio::test]
async fn an_explicit_verification_rewrites_an_existing_manifest_and_a_default_one_does_not() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_e2e_fixture(&pool, &fixture("c", false)).await.unwrap();
    let attested = SeedFixture {
        rewrite_verification: true,
        verification: "adapter_attested",
        ceiling_role: "attested-ceiling",
        ..fixture("c", false)
    };
    seed_e2e_fixture(&pool, &attested).await.unwrap();
    let v = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT verification FROM channel_manifest WHERE type = 'fx-type'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(v(pool.clone()).await, "adapter_attested");
    seed_e2e_fixture(&pool, &fixture("c", false)).await.unwrap();
    assert_eq!(
        v(pool.clone()).await,
        "adapter_attested",
        "no --verification: the manifest is left alone"
    );
}

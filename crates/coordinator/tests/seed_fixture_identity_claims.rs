//! `kubeclaw-coordinator seed-e2e-fixture --capability-identity-claims/--tool-identity-claims`,
//! driven through the REAL binary (not a function), against real Postgres.
use kubeclaw_store::registry;
use std::process::Command;

/// The e2e database relaxes the image digest check; this test's migrated database does not.
const TOOL_IMAGE: &str =
    "tool-workspace-read@sha256:0000000000000000000000000000000000000000000000000000000000000000";

#[tokio::test]
async fn the_seed_command_stores_identity_claims_for_capabilities_and_tools() {
    let (url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let url2 = url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
            .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
            .args([
                "seed-e2e-fixture",
                "--database-url",
                &url2,
                "--channel-instance-id",
                "seed-chan",
                "--channel-type",
                "http",
                "--principal-username",
                "seed-user",
                "--register-capability",
                "echo:http://echo:8080/mcp:",
                "--capability-identity-claims",
                r#"echo:{"username":true,"groups":{"prefixes":["auth"]}}"#,
                "--register-tool",
                &format!("probe:{TOOL_IMAGE}:"),
                "--tool-identity-claims",
                r#"probe:{"email":true}"#,
                "--register-tool",
                &format!("plain:{TOOL_IMAGE}:"),
            ])
            .output()
            .expect("spawn kubeclaw-coordinator seed-e2e-fixture")
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("CHANNEL_CREDENTIAL="),
        "the credential line the harness greps for"
    );
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let cap = registry::get_capability(&pool, "echo")
        .await
        .unwrap()
        .unwrap();
    let decl = cap.identity_claims.expect("capability declaration stored");
    assert!(decl.username && !decl.email);
    let probe = registry::get_tool(&pool, "probe").await.unwrap().unwrap();
    assert!(
        probe
            .identity_claims
            .expect("tool declaration stored")
            .email
    );
    // positive control: a tool registered without the flag declares nothing (NULL)
    assert_eq!(
        registry::get_tool(&pool, "plain")
            .await
            .unwrap()
            .unwrap()
            .identity_claims,
        None
    );
    // a hook_config left by an earlier PUT (#122 #123); the re-seed below must reset it too
    sqlx::query(
        r#"UPDATE capability_manifest SET hook_config = '{"kubeclaw.on_turn_pre":{"budget_secs":20}}' WHERE name = 'echo'"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    // a re-seed with the flag omitted CLEARS the previous declaration (ON CONFLICT replaces it)
    let out = tokio::task::spawn_blocking({
        let url = url.clone();
        move || {
            Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
                .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
                .args([
                    "seed-e2e-fixture",
                    "--database-url",
                    &url,
                    "--channel-instance-id",
                    "seed-chan",
                    "--channel-type",
                    "http",
                    "--principal-username",
                    "seed-user",
                    "--register-capability",
                    "echo:http://echo:8080/mcp:",
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        registry::get_capability(&pool, "echo")
            .await
            .unwrap()
            .unwrap()
            .identity_claims,
        None
    );
    let hook_config: String =
        sqlx::query_scalar("SELECT hook_config::text FROM capability_manifest WHERE name = 'echo'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hook_config, "{}");
}

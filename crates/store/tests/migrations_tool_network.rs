//! Migration 0134 (docs/specs/2026-10-26-v2-egress-profiles.md, amendment 2027-01-01): `tool_manifest.network`, a tool's declared
//! need for an operator egress profile, as the registry writers store it and the readers return it.
use kubeclaw_store::registry::{
    get_tool, list_tools, put_tool, tool_network_from_db, ToolManifest, ToolNetwork,
};
use serde_json::json;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool(network: Option<ToolNetwork>) -> ToolManifest {
    ToolManifest {
        network,
        requires_approval: false,
        parallel_safe: false,
        uses: Default::default(),
        name: "t".to_string(),
        image: format!("ghcr.io/kubeclaw/t@sha256:{DIGEST}"),
        description: "t".to_string(),
        args_json_schema: json!({"type": "object"}),
        credentials: vec![],
        resources: json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background: None,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        user_services: false,
        exec: None,
        volumes: vec![],
    }
}

#[tokio::test]
async fn the_migration_file_is_0134_and_applied() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 134")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("tool network"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0134_tool_network.sql")
        .is_file());
}

#[tokio::test]
async fn the_network_column_accepts_only_profile_or_null() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_tool(&pool, &tool(None)).await.unwrap();
    let set = |v: Option<&'static str>| {
        sqlx::query("UPDATE tool_manifest SET network = $1 WHERE name = 't'")
            .bind(v)
            .execute(&pool)
    };
    set(Some("profile")).await.unwrap();
    set(None).await.unwrap();
    let err = set(Some("broker")).await.unwrap_err();
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("23514"),
        "a value other than 'profile' is a CHECK violation"
    );
}

#[tokio::test]
async fn a_declared_network_round_trips_and_an_undeclared_one_reads_none() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_tool(&pool, &tool(Some(ToolNetwork::Profile)))
        .await
        .unwrap();
    let got = get_tool(&pool, "t").await.unwrap().unwrap();
    assert_eq!(got.network, Some(ToolNetwork::Profile));
    assert_eq!(
        serde_json::to_value(&got).unwrap()["network"],
        json!("profile")
    );
    assert_eq!(
        list_tools(&pool).await.unwrap()[0].network,
        Some(ToolNetwork::Profile),
        "the list reader carries it too"
    );
    let stored: Option<String> =
        sqlx::query_scalar("SELECT network FROM tool_manifest WHERE name = 't'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("profile"));
    let sql_rows = kubeclaw_store::registry::load_tool_manifest_sql_rows(&pool)
        .await
        .unwrap();
    assert_eq!(
        sql_rows[0].network.as_deref(),
        Some("profile"),
        "the coordinator's reader selects it"
    );

    put_tool(&pool, &tool(None)).await.unwrap();
    let got = get_tool(&pool, "t").await.unwrap().unwrap();
    assert_eq!(got.network, None, "an update can drop it");
    assert!(
        serde_json::to_value(&got).unwrap().get("network").is_none(),
        "an undeclared tool serializes exactly as before"
    );
}

#[test]
fn tool_network_from_db_fails_closed() {
    assert_eq!(tool_network_from_db("t", None), None);
    assert_eq!(
        tool_network_from_db("t", Some("profile")),
        Some(ToolNetwork::Profile)
    );
    assert_eq!(
        tool_network_from_db("t", Some("x")),
        Some(ToolNetwork::Profile),
        "a value past the CHECK requires a binding rather than running unprofiled"
    );
}

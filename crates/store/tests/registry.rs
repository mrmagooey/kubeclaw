//! Integration tests for `kubeclaw_store::registry` against a real
//! (testcontainers) Postgres -- round trips, upsert-replaces, and the
//! `channel_manifest` in-use delete (R7).

use kubeclaw_store::registry::{
    delete_capability, delete_channel, delete_tool, get_capability, get_channel, get_tool,
    list_capabilities, list_channels, list_tools, put_capability, put_channel, put_tool,
    CapabilityManifest, ChannelManifest, InUse, PutOutcome, ToolManifest,
};
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn a_tool(name: &str, credentials: Vec<String>) -> ToolManifest {
    ToolManifest {
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        description: "a test tool".to_string(),
        args_json_schema: serde_json::json!({}),
        credentials,
        resources: serde_json::json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
    }
}

#[tokio::test]
async fn tool_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;

    assert_eq!(
        get_tool(&pool, "http_get").await.unwrap(),
        None,
        "must not exist yet"
    );

    let m = a_tool("http_get", vec!["echo-passthrough".to_string()]);
    let outcome = put_tool(&pool, &m).await.unwrap();
    assert_eq!(outcome, PutOutcome::Created);

    let fetched = get_tool(&pool, "http_get").await.unwrap();
    assert_eq!(fetched, Some(m.clone()));

    let listed = list_tools(&pool).await.unwrap();
    assert_eq!(listed, vec![m]);

    assert!(
        delete_tool(&pool, "http_get").await.unwrap(),
        "delete must report true for an existing row"
    );
    assert_eq!(get_tool(&pool, "http_get").await.unwrap(), None);
    assert!(
        !delete_tool(&pool, "http_get").await.unwrap(),
        "deleting a nonexistent row must report false, not error"
    );
}

#[tokio::test]
async fn put_tool_replaces_an_existing_row_and_reports_the_old_credentials() {
    let (pool, _c) = test_pool().await;

    let v1 = a_tool("http_get", vec!["echo-passthrough".to_string()]);
    assert_eq!(put_tool(&pool, &v1).await.unwrap(), PutOutcome::Created);

    let mut v2 = a_tool(
        "http_get",
        vec!["echo-passthrough".to_string(), "web-fetch".to_string()],
    );
    v2.description = "an updated description".to_string();
    let outcome = put_tool(&pool, &v2).await.unwrap();
    assert_eq!(
        outcome,
        PutOutcome::Updated {
            old_credentials: vec!["echo-passthrough".to_string()]
        }
    );

    let fetched = get_tool(&pool, "http_get").await.unwrap().unwrap();
    assert_eq!(
        fetched, v2,
        "the row must now reflect the new manifest, not the old one"
    );
    assert_eq!(
        list_tools(&pool).await.unwrap().len(),
        1,
        "an upsert must not create a second row"
    );
}

fn a_capability(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        endpoint: "http://capability-echo:8080/mcp".to_string(),
        credentials: vec![],
        hooks: vec!["kubeclaw/on_turn_pre".to_string()],
    }
}

#[tokio::test]
async fn capability_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;
    let m = a_capability("echo");
    assert_eq!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        get_capability(&pool, "echo").await.unwrap(),
        Some(m.clone())
    );
    assert_eq!(list_capabilities(&pool).await.unwrap(), vec![m]);
    assert!(delete_capability(&pool, "echo").await.unwrap());
    assert_eq!(get_capability(&pool, "echo").await.unwrap(), None);
}

fn a_channel(type_: &str) -> ChannelManifest {
    ChannelManifest {
        type_: type_.to_string(),
        image: format!("ghcr.io/kubeclaw/kubeclaw-channel-{type_}@sha256:{REAL_DIGEST}"),
        credential_mode: "brokered".to_string(),
        verification: "none".to_string(),
        features: serde_json::json!({
            "streaming": false, "attachments": false, "threads": false,
            "reactions": false, "max_message_bytes": 65536
        }),
    }
}

#[tokio::test]
async fn channel_put_get_list_delete_round_trips() {
    let (pool, _c) = test_pool().await;
    let m = a_channel("http");
    assert_eq!(put_channel(&pool, &m).await.unwrap(), PutOutcome::Created);
    assert_eq!(get_channel(&pool, "http").await.unwrap(), Some(m.clone()));
    assert_eq!(list_channels(&pool).await.unwrap(), vec![m]);
    assert!(delete_channel(&pool, "http").await.unwrap());
    assert_eq!(get_channel(&pool, "http").await.unwrap(), None);
}

/// R7, the security property under test: a `channel_manifest` still
/// referenced by a `channel_instance` must refuse to delete, and the row
/// must survive. Mutation that must make this test fail: replace
/// `delete_channel`'s SQLSTATE-23503 match arm with `Err(e) => Err(e.into())`
/// (i.e. let the raw FK-violation error propagate untyped) -- the
/// `downcast_ref::<InUse>()` assertion below would then fail.
#[tokio::test]
async fn deleting_a_still_referenced_channel_manifest_is_refused_and_the_row_survives() {
    let (pool, _c) = test_pool().await;
    let m = a_channel("http");
    put_channel(&pool, &m).await.unwrap();

    // Positive control first: an UNREFERENCED channel manifest of the same
    // shape deletes cleanly, so the refusal below is about the reference,
    // not about delete_channel being broken outright.
    let unreferenced = a_channel("http-unreferenced");
    put_channel(&pool, &unreferenced).await.unwrap();
    assert!(delete_channel(&pool, "http-unreferenced").await.unwrap());

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('http-main', 'http', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .expect("insert channel_instance referencing 'http'");

    let err = delete_channel(&pool, "http").await.unwrap_err();
    assert!(
        err.downcast_ref::<InUse>().is_some(),
        "must be the typed InUse error, not a raw database error: {err:?}"
    );

    let survives = get_channel(&pool, "http").await.unwrap();
    assert_eq!(survives, Some(m), "the row must survive a refused delete");
}

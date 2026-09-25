//! Integration tests for `kubeclaw_store::registry` against a real
//! (testcontainers) Postgres -- round trips, upsert-replaces, and the
//! `channel_manifest` in-use delete (R7).

use kubeclaw_store::registry::{
    delete_capability, delete_channel, delete_tool, get_capability, get_channel, get_tool,
    list_capabilities, list_channels, list_tools, put_capability, put_channel, put_tool,
    CapabilityManifest, ChannelManifest, ChannelPutOutcome, InUse, PutOutcome, ToolManifest,
};
use sqlx::postgres::PgPoolOptions;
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
    // max_connections above the default (10): the concurrent-put race test
    // below fires ~20 simultaneous put_tool calls and needs enough real
    // connections in flight for the race window to actually open, not to
    // be serialized by pool exhaustion before it ever reaches the lock.
    let pool = PgPoolOptions::new()
        .max_connections(25)
        .connect(&url)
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
    assert_eq!(
        put_channel(&pool, &m).await.unwrap(),
        ChannelPutOutcome::Created
    );
    assert_eq!(get_channel(&pool, "http").await.unwrap(), Some(m.clone()));
    assert_eq!(list_channels(&pool).await.unwrap(), vec![m]);
    assert!(delete_channel(&pool, "http").await.unwrap());
    assert_eq!(get_channel(&pool, "http").await.unwrap(), None);
}

/// R2 applied to `channel_manifest`: `credential_mode`/`verification` carry
/// no `credentials` column but are just as load-bearing -- a change takes
/// effect for every existing `channel_instance` of this type on the very
/// next turn. `put_channel` must report the OLD values on an update, not an
/// always-empty placeholder. Mutation that must make this test fail: read
/// the NEW `credential_mode`/`verification` instead of the OLD ones (or
/// read them after the `INSERT ... ON CONFLICT` instead of before).
#[tokio::test]
async fn put_channel_replaces_an_existing_row_and_reports_the_old_credential_mode_and_verification()
{
    let (pool, _c) = test_pool().await;

    let mut v1 = a_channel("http");
    v1.credential_mode = "brokered".to_string();
    v1.verification = "none".to_string();
    assert_eq!(
        put_channel(&pool, &v1).await.unwrap(),
        ChannelPutOutcome::Created
    );

    let mut v2 = a_channel("http");
    v2.credential_mode = "local".to_string();
    v2.verification = "oidc_jwt".to_string();
    let outcome = put_channel(&pool, &v2).await.unwrap();
    assert_eq!(
        outcome,
        ChannelPutOutcome::Updated {
            old_credential_mode: "brokered".to_string(),
            old_verification: "none".to_string(),
        },
        "an update must report the OLD credential_mode/verification, not the new ones"
    );

    let fetched = get_channel(&pool, "http").await.unwrap().unwrap();
    assert_eq!(
        fetched, v2,
        "the row must now reflect the new manifest, not the old one"
    );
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

/// Concurrency (put_tool must serialise writers on the same name): under
/// READ COMMITTED, two concurrent `put_tool` calls for a name with no
/// existing row can both read `None` and both report `Created` (create
/// race), or both read the same stale pre-image and both report the same
/// `old_credentials` (update race, and the audit log then misses a
/// credential change). Fires ~20 concurrent `put_tool` calls on one
/// brand-new name, each with a distinct credential set, and asserts
/// exactly one `Created` and that every `Updated`'s `old_credentials`
/// equals a credential set some OTHER call actually wrote -- never a
/// fabricated value. Mutation that must make this test fail: remove the
/// `pg_advisory_xact_lock` line from `put_tool`.
#[tokio::test]
async fn concurrent_put_tool_on_one_name_serializes_and_never_fabricates_old_credentials() {
    let (pool, _c) = test_pool().await;

    const N: usize = 20;
    let name = "concurrent-tool";
    let credential_sets: Vec<Vec<String>> = (0..N).map(|i| vec![format!("cred-{i}")]).collect();

    let mut handles = Vec::with_capacity(N);
    for creds in &credential_sets {
        let pool = pool.clone();
        let m = ToolManifest {
            name: name.to_string(),
            image: format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
            description: "a concurrently-written test tool".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: creds.clone(),
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
        };
        handles.push(tokio::spawn(async move { put_tool(&pool, &m).await }));
    }

    let mut created_count = 0;
    let mut updated_old_sets = Vec::with_capacity(N - 1);
    for h in handles {
        match h
            .await
            .expect("task must not panic")
            .expect("put_tool must not error")
        {
            PutOutcome::Created => created_count += 1,
            PutOutcome::Updated { old_credentials } => updated_old_sets.push(old_credentials),
        }
    }

    assert_eq!(
        created_count, 1,
        "exactly one of {N} concurrent puts on a brand-new name must observe no existing row"
    );
    assert_eq!(updated_old_sets.len(), N - 1);
    for old in &updated_old_sets {
        assert!(
            credential_sets.contains(old),
            "an Updated's old_credentials must be a set some caller actually wrote, never a fabricated value: {old:?}"
        );
    }
}

//! Integration test for the startup catalog-drift check
//! (crates/coordinator/src/admin/catalog_drift.rs): a real (testcontainers)
//! Postgres with registered manifests, and an in-process `Catalog`.

use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination};
use kubeclaw_coordinator::admin::catalog_drift::{find_catalog_drift, DriftedCredential};
use kubeclaw_store::registry::{put_capability, put_tool, CapabilityManifest, ToolManifest};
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

fn catalog_with(ids: &[&str]) -> Catalog {
    Catalog {
        entries: ids
            .iter()
            .map(|id| CatalogEntry {
                id: id.to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            })
            .collect(),
    }
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Positive control (no drift) and the property under test (drift on both
/// a tool and a capability) in one test, so the empty-result case cannot
/// pass merely because the query silently returns nothing for everything.
/// Mutation that must make this fail: change `!known.contains(...)` to
/// `known.contains(...)` in `find_catalog_drift` (inverting the check).
#[tokio::test]
async fn find_catalog_drift_reports_only_credential_ids_absent_from_the_catalog() {
    let (pool, _c) = test_pool().await;

    put_tool(
        &pool,
        &ToolManifest {
            name: "http_get".to_string(),
            image: format!("ghcr.io/kubeclaw/http-get@sha256:{REAL_DIGEST}"),
            description: "x".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec!["echo-passthrough".to_string()],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
        },
    )
    .await
    .unwrap();

    // Positive control: every credential id resolves -- no drift.
    let no_drift = find_catalog_drift(&pool, &catalog_with(&["echo-passthrough"]))
        .await
        .unwrap();
    assert_eq!(no_drift, Vec::new());

    put_capability(
        &pool,
        &CapabilityManifest {
            name: "echo".to_string(),
            image: format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
            endpoint: "http://capability-echo:8080/mcp".to_string(),
            credentials: vec!["typo-cred".to_string()],
            hooks: vec![],
        },
    )
    .await
    .unwrap();

    // The property under test: a catalog that no longer carries
    // "echo-passthrough" AND never carried "typo-cred" surfaces both.
    let drift = find_catalog_drift(&pool, &catalog_with(&["some-other-cred"]))
        .await
        .unwrap();
    let mut drift = drift;
    drift.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        drift,
        vec![
            DriftedCredential {
                kind: "capability",
                name: "echo".to_string(),
                credential_id: "typo-cred".to_string()
            },
            DriftedCredential {
                kind: "tool",
                name: "http_get".to_string(),
                credential_id: "echo-passthrough".to_string()
            },
        ]
    );
}

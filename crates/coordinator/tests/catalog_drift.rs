//! Integration test for the startup catalog-drift check
//! (crates/coordinator/src/admin/catalog_drift.rs): a real (testcontainers)
//! Postgres with registered manifests, and an in-process `Catalog`.

use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination};
use kubeclaw_coordinator::admin::catalog_drift::{
    find_catalog_drift, log_catalog_drift, DriftedCredential,
};
use kubeclaw_store::registry::{
    put_capability, put_channel, put_tool, CapabilityManifest, ChannelManifest, ToolManifest,
};
use sqlx::PgPool;
use std::sync::Arc;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- same pattern as
/// `tests/admin_channel_tokens.rs`'s `CapturingWriter`/`shared_log_buf`
/// (see that file's doc comment for why this is a process-wide GLOBAL
/// default rather than a per-test scoped one).
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG_BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG_BUF
        .get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CapturingWriter(buf.clone()))
                .with_ansi(false)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    shared_log_buf();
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
                websocket: false,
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

/// B10: `allowed_entries` gets the same drift check tool/capability
/// `credentials` already get. Positive control (no drift) and the property
/// under test (drift on a channel's dangling entry) in one test, same
/// shape as `find_catalog_drift_reports_only_credential_ids_absent_from_the_catalog`
/// above -- the no-drift case cannot pass merely because the channel loop
/// is missing or silently empty.
#[tokio::test]
async fn find_catalog_drift_reports_a_channel_allowed_entries_id_absent_from_the_catalog() {
    let (pool, _c) = test_pool().await;

    put_channel(
        &pool,
        &ChannelManifest {
            type_: "signal".to_string(),
            image: format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}"),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: serde_json::json!({}),
            allowed_entries: vec!["tunnel-echo".to_string()],
            verification_config: None,
        },
    )
    .await
    .unwrap();

    // Positive control: every allowed_entries id resolves -- no drift.
    let no_drift = find_catalog_drift(&pool, &catalog_with(&["tunnel-echo"]))
        .await
        .unwrap();
    assert_eq!(no_drift, Vec::new());

    put_channel(
        &pool,
        &ChannelManifest {
            type_: "signal".to_string(),
            image: format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}"),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: serde_json::json!({}),
            allowed_entries: vec!["tunnel-echo".to_string(), "stale-entry".to_string()],
            verification_config: None,
        },
    )
    .await
    .unwrap();

    // The property under test: "stale-entry" is in allowed_entries but not
    // in the catalog.
    let drifted = find_catalog_drift(&pool, &catalog_with(&["tunnel-echo"]))
        .await
        .unwrap();
    assert_eq!(
        drifted,
        vec![DriftedCredential {
            kind: "channel",
            name: "signal".to_string(),
            credential_id: "stale-entry".to_string(),
        }]
    );
}

/// B10: the warning this drift produces is the operator-visible half of
/// the check -- `find_catalog_drift` returning the right data is not
/// enough on its own, since `run_server` only ever acts on it by logging.
/// Uses the same `CapturingWriter`/`shared_log_buf` pattern
/// `tests/admin_channel_tokens.rs` uses to assert on a `tracing` line.
#[tokio::test]
async fn log_catalog_drift_warns_on_a_dangling_channel_allowed_entries_id() {
    let (pool, _c) = test_pool().await;

    put_channel(
        &pool,
        &ChannelManifest {
            type_: "signal".to_string(),
            image: format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}"),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: serde_json::json!({}),
            allowed_entries: vec!["tunnel-echo".to_string(), "stale-entry".to_string()],
            verification_config: None,
        },
    )
    .await
    .unwrap();

    let drifted = find_catalog_drift(&pool, &catalog_with(&["tunnel-echo"]))
        .await
        .unwrap();

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();
    log_catalog_drift(&drifted);
    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text.contains("channel")
            && log_text.contains("signal")
            && log_text.contains("stale-entry")
            && log_text.contains(
                "registered manifest references a credential id absent from the loaded catalog"
            ),
        "a dangling channel allowed_entries id must emit a warning naming its kind/name/id: {log_text}"
    );
}

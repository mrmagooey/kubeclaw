//! Integration test for the startup catalog-drift check
//! (crates/coordinator/src/admin/catalog_drift.rs): a real (`kubeclaw-test-support`)
//! Postgres with registered manifests, and an in-process `Catalog`.

use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, SecretRef};
use kubeclaw_coordinator::admin::catalog_drift::{
    find_catalog_drift, log_catalog_drift, DriftedCredential,
};
use kubeclaw_store::registry::{
    put_capability, put_channel, put_channel_instance, put_tool, CapabilityManifest,
    ChannelManifest, ToolManifest,
};
use kubeclaw_store::GroupPolicy;
use sqlx::PgPool;
use std::sync::Arc;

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

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    shared_log_buf();
    kubeclaw_test_support::fresh_db().await
}

fn catalog_with(ids: &[&str]) -> Catalog {
    Catalog {
        entries: ids
            .iter()
            .map(|id| CatalogEntry {
                requests: None,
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

/// A catalog holding exactly one `Destination::Verify` entry named `id` --
/// the "real Verify entry" shape the drift check's new reference-site scan
/// must treat as clean. `credential_ref: Some(..)` because the Verify
/// `oneOf` arm's schema requires it (§4.5); content is irrelevant here,
/// only `Destination::Verify`'s variant tag is checked.
fn verify_only_catalog_with_id(id: &str) -> Catalog {
    Catalog {
        entries: vec![CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Verify {
                algorithm: "hmac_sha256".to_string(),
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "slack-signing-secret".to_string(),
                key: "secret".to_string(),
            }),
        }],
    }
}

/// Registers a `signed_webhook`-typed channel manifest named `type_` (the
/// FK `channel_instance.type` needs a row to exist) and one channel
/// instance naming `credential_id` as its `verification_credential`. Bypasses
/// the admin HTTP route entirely (direct `put_channel`/`put_channel_instance`
/// calls) -- the store layer itself places no constraint on what
/// `verification_credential` names, by design (that's the admin route's and
/// this drift check's job), so this helper can seed any triple a test needs,
/// including a dangling or wrong-kind one.
async fn seed_channel_instance_with_verification_credential(
    pool: &PgPool,
    instance_id: &str,
    credential_id: &str,
) {
    put_channel(
        pool,
        &ChannelManifest {
            type_: "slack".to_string(),
            image: Some(format!("ghcr.io/kubeclaw/slack@sha256:{REAL_DIGEST}")),
            credential_mode: "brokered".to_string(),
            verification: "signed_webhook".to_string(),
            features: Some(serde_json::json!({})),
            allowed_entries: vec![],
            verification_config: Some(serde_json::json!({})),
        },
    )
    .await
    .unwrap();
    put_channel_instance(
        pool,
        instance_id,
        "slack",
        &serde_json::json!({}),
        None,
        Some(credential_id),
        Some("T1"),
        None,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
}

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
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "http_get".to_string(),
            image: format!("ghcr.io/kubeclaw/http-get@sha256:{REAL_DIGEST}"),
            description: "x".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec!["echo-passthrough".to_string()],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background: None,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            volumes: vec![],
            network: None,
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
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            uses: Default::default(),
            name: "echo".to_string(),
            image: format!("ghcr.io/kubeclaw/echo@sha256:{REAL_DIGEST}"),
            endpoint: "http://capability-echo:8080/mcp".to_string(),
            credentials: vec!["typo-cred".to_string()],
            user_credentials: Vec::new(),
            hooks: vec![],
            hook_config: Default::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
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
            image: Some(format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}")),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: Some(serde_json::json!({})),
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
            image: Some(format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}")),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: Some(serde_json::json!({})),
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

/// Risk 97 gap-closure, 4th reference-site scan: a channel_instance's
/// `verification_credential` naming no catalog entry at all is flagged.
#[tokio::test]
async fn find_catalog_drift_flags_a_verification_credential_with_no_catalog_entry() {
    let (pool, _c) = test_pool().await;

    seed_channel_instance_with_verification_credential(&pool, "slack-1", "ghost-secret").await;

    let drifted = find_catalog_drift(&pool, &Catalog { entries: vec![] })
        .await
        .unwrap();
    assert!(
        drifted
            .iter()
            .any(|d| d.kind == "channel_instance_verification"
                && d.name == "slack-1"
                && d.credential_id == "ghost-secret"),
        "a verification_credential with no catalog entry must be flagged: {drifted:?}"
    );
}

/// A `verification_credential` that DOES resolve in the catalog, but to a
/// non-`Verify` entry (e.g. a real `Host` entry whose id happens to
/// collide), is flagged just the same -- the entry existing is not enough;
/// it must be the right kind, or `/verify/{entry_id}` would 403 it later.
#[tokio::test]
async fn find_catalog_drift_flags_a_verification_credential_naming_a_non_verify_entry() {
    let (pool, _c) = test_pool().await;

    seed_channel_instance_with_verification_credential(&pool, "slack-1", "anthropic").await;

    let drifted = find_catalog_drift(&pool, &catalog_with(&["anthropic"]))
        .await
        .unwrap();
    assert!(
        drifted
            .iter()
            .any(|d| d.kind == "channel_instance_verification" && d.name == "slack-1"),
        "a verification_credential naming a real but non-Verify entry must be flagged: {drifted:?}"
    );
}

/// Positive control for both tests above: a `verification_credential`
/// naming a real `Verify`-kind entry is clean.
#[tokio::test]
async fn find_catalog_drift_is_clean_for_a_verification_credential_naming_a_real_verify_entry() {
    let (pool, _c) = test_pool().await;

    seed_channel_instance_with_verification_credential(&pool, "slack-1", "slack-verify").await;

    let catalog = verify_only_catalog_with_id("slack-verify");
    let drifted = find_catalog_drift(&pool, &catalog).await.unwrap();
    assert!(
        !drifted
            .iter()
            .any(|d| d.kind == "channel_instance_verification"),
        "a verification_credential naming a real Verify entry must not be flagged: {drifted:?}"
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
            image: Some(format!("ghcr.io/kubeclaw/signal@sha256:{REAL_DIGEST}")),
            credential_mode: "local".to_string(),
            verification: "none".to_string(),
            features: Some(serde_json::json!({})),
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

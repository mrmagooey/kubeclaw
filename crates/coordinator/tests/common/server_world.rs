//! Fixtures shared by `tests/server_wiring.rs` and `tests/server_serve.rs` (included with `#[path]`, so it is not a test target).
//! They build the inputs of the library startup stages without reading the process environment per test: the process environment
//! is set ONCE (every `KUBECLAW_*` variable of the host removed first), `CoordinatorConfig::from_env()` is called on it, and each
//! test then edits the public fields of the config it gets back.
#![allow(dead_code)]

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::gateway::token_review::TokenReviewer;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::server::{build_wiring, Base, Externals, StartupParams, Wiring};
use kubeclaw_coordinator::CoordinatorConfig;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

static ENV: std::sync::Once = std::sync::Once::new();

/// A config for `KUBECLAW_JOB_RUNNER=none` with default everything else. Its binds are the defaults (the tests that bind set
/// their own), its database URL is a dummy (the tests pass a pool).
pub fn config() -> CoordinatorConfig {
    ENV.call_once(|| {
        let host: Vec<String> = std::env::vars()
            .map(|(k, _)| k)
            .filter(|k| k.starts_with("KUBECLAW_"))
            .collect();
        for k in host {
            std::env::remove_var(k);
        }
        for (k, v) in [
            ("KUBECLAW_JOB_RUNNER", "none"),
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@127.0.0.1:1/k"),
            ("KUBECLAW_CATALOG_PATH", "/nonexistent/catalog.json"),
            ("KUBECLAW_KEYRING_PATH", "/nonexistent/keyring.json"),
            (
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
                "http://broker.invalid/anthropic",
            ),
        ] {
            std::env::set_var(k, v);
        }
    });
    CoordinatorConfig::from_env().expect("the fixed test environment parses")
}

/// The stage-1 result for `config`, with the defaults the parsers give for unset variables.
pub fn params(config: CoordinatorConfig) -> StartupParams {
    StartupParams {
        config,
        listener_tls: None,
        capability_roots: Vec::new(),
        context_window_tokens: kubeclaw_coordinator::turn::context::parse_context_window(None)
            .unwrap(),
        max_output_tokens: kubeclaw_coordinator::turn::context::DEFAULT_MAX_OUTPUT_TOKENS,
        thinking_budget: None,
        large_attachment_max_bytes: kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES,
        default_system_prompt: None,
        drain: std::time::Duration::ZERO,
    }
}

/// `build_wiring` over `pool` with the three fakes: a job runner with nothing canned, `reviewer`, and a model that has no script.
pub async fn wiring(
    pool: PgPool,
    config: CoordinatorConfig,
    catalog: Catalog,
    reviewer: Arc<dyn TokenReviewer>,
) -> anyhow::Result<Wiring> {
    wiring_with_llm(
        pool,
        config,
        catalog,
        reviewer,
        Arc::new(FakeLlm::scripted(vec![])),
    )
    .await
}

/// [`wiring`] with a chosen model.
pub async fn wiring_with_llm(
    pool: PgPool,
    config: CoordinatorConfig,
    catalog: Catalog,
    reviewer: Arc<dyn TokenReviewer>,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
) -> anyhow::Result<Wiring> {
    build_wiring(
        Base {
            params: params(config),
            pool,
            readiness: kubeclaw_coordinator::readiness::Readiness::new(
                kubeclaw_coordinator::readiness::CHECK_INTERVAL,
            ),
            singleton: None,
            replica: None,
            early_health: None,
            catalog,
            keyring: KeyRing::generate("k1"),
            egress_profiles: Arc::new(kubeclaw_coordinator::egress::EgressProfiles::default()),
        },
        Externals {
            jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
            token_reviewer: reviewer,
            llm,
        },
    )
    .await
}

/// Serves the gateway router of `wiring` on a free loopback port (no `serve`, so nothing else is bound).
pub async fn serve_gateway_http(wiring: &Wiring) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = kubeclaw_coordinator::gateway::router(wiring.gateway_state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

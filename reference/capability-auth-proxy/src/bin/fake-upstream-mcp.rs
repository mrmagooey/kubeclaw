//! TEST FIXTURE entrypoint: runs the fake upstream MCP server. Not production.

use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let token_file = std::env::var("FAKE_UPSTREAM_TOKEN_FILE")
        .map_err(|_| anyhow::anyhow!("FAKE_UPSTREAM_TOKEN_FILE is required"))?;
    let bind = std::env::var("FAKE_UPSTREAM_BIND").unwrap_or_else(|_| "127.0.0.1:9090".into());
    let state = capability_auth_proxy::fixture::FixtureState::new(PathBuf::from(token_file));
    capability_auth_proxy::fixture::serve(&bind, state).await
}

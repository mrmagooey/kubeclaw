use capability_auth_proxy::proxy::{serve, ProxyConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    serve(ProxyConfig::from_env()?).await
}

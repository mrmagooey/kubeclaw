use std::sync::Arc;

use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::{ConnectionRegistry, CoordinatorConfig};
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use tonic::transport::Server;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let config = CoordinatorConfig::from_env()?;
    let registry = Arc::new(ConnectionRegistry::new());
    let service = ChannelServiceImpl::new(registry);

    tracing::info!(bind = %config.grpc_bind, "kubeclaw-coordinator starting");
    Server::builder()
        .add_service(ChannelServiceServer::new(service))
        .serve(config.grpc_bind)
        .await?;
    Ok(())
}

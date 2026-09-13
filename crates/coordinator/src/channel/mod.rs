pub mod auth;
pub mod registry;

use std::pin::Pin;
use std::sync::Arc;

use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload, channel_service_server::ChannelService, ChannelMsg,
    CoordinatorMsg,
};
use registry::ConnectionRegistry;
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

pub type SessionStream =
    Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

pub struct ChannelServiceImpl {
    registry: Arc<ConnectionRegistry>,
}

impl ChannelServiceImpl {
    pub fn new(registry: Arc<ConnectionRegistry>) -> Self {
        ChannelServiceImpl { registry }
    }
}

#[tonic::async_trait]
impl ChannelService for ChannelServiceImpl {
    type SessionStream = SessionStream;

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        // Presence-only check; see auth.rs's doc comment for why value
        // verification is deliberately deferred to a later task.
        auth::require_credential(&request)?;

        let inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(handle_connection(self.registry.clone(), inbound, tx));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Reads the mandatory first `Register` frame, attaches this connection to
/// the registry under its declared `instance_id`, then idles, draining (and
/// discarding) anything else the adapter sends. Turn semantics for
/// `Inbound`/`Ack`/`Error` land in the turn-loop task; Task 1's job is only
/// registration and routing.
async fn handle_connection(
    registry: Arc<ConnectionRegistry>,
    mut inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
) {
    let instance_id = match inbound.next().await {
        Some(Ok(ChannelMsg {
            payload: Some(ChannelPayload::Register(register)),
        })) => {
            registry.attach(
                register.instance_id.clone(),
                register.features.unwrap_or_default(),
                tx,
            );
            register.instance_id
        }
        _ => return, // non-conforming first frame: nothing to attach, connection dropped
    };

    while let Some(msg) = inbound.next().await {
        if msg.is_err() {
            break;
        }
        // Inbound/Ack/Error handling is out of Task 1's scope.
    }
    registry.disconnect(&instance_id);
}

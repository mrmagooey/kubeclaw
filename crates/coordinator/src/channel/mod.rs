pub mod auth;
pub mod registry;
pub mod sink;

use std::pin::Pin;
use std::sync::Arc;

use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload, channel_service_server::ChannelService, ChannelMsg,
    CoordinatorMsg, Error as WireError, Inbound, OutboundEnd,
};
use registry::ConnectionRegistry;
use sink::RegistryOutboundSink;
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

use crate::ids::TurnId;
use crate::turn::{run_turn, OutboundSink, TurnContext, TurnDeps};

pub type SessionStream =
    Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

pub struct ChannelServiceImpl {
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
}

impl ChannelServiceImpl {
    /// `deps.outbound` must be the exact same `Arc<RegistryOutboundSink>`
    /// passed as `sink` (coerced to `Arc<dyn OutboundSink>`) -- this is
    /// what lets `handle_inbound` below call `sink.bind_turn` on the same
    /// instance `run_turn` will later call `send_start`/`send_end`
    /// through. `kubeclaw-coordinator`'s `main.rs` is the only place that
    /// constructs both from one `Arc::clone`.
    pub fn new(
        registry: Arc<ConnectionRegistry>,
        deps: Arc<TurnDeps>,
        sink: Arc<RegistryOutboundSink>,
    ) -> Self {
        ChannelServiceImpl {
            registry,
            deps,
            sink,
        }
    }
}

#[tonic::async_trait]
impl ChannelService for ChannelServiceImpl {
    type SessionStream = SessionStream;

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        // Presence-only check here; the per-instance *value* check
        // (`auth::verify_channel_credential`) happens once the first
        // frame names an instance_id, inside `handle_connection` below.
        let credential = auth::require_credential(&request)?;

        let inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(handle_connection(
            self.registry.clone(),
            self.deps.clone(),
            self.sink.clone(),
            credential,
            inbound,
            tx,
        ));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Reads the mandatory first `Register` frame, verifies the presented
/// credential against this instance's own Postgres-stored secret, attaches
/// the connection to the registry, then dispatches every subsequent
/// `Inbound` frame to its own turn (architecture §7 steps 1-4 resolve here;
/// steps 5-10 are `run_turn`'s). `Ack`/`Error` frames are read and
/// discarded -- there is no coordinator-side reaction to either in M2a.
async fn handle_connection(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    credential: String,
    mut inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
) {
    let instance_id = match inbound.next().await {
        Some(Ok(ChannelMsg {
            payload: Some(ChannelPayload::Register(register)),
        })) => {
            match auth::verify_channel_credential(&deps.pool, &register.instance_id, &credential)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(
                        instance_id = %register.instance_id,
                        "rejecting Session: credential did not match this channel instance"
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "credential verification query failed");
                    return;
                }
            }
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
        let Ok(msg) = msg else { break };
        if let Some(ChannelPayload::Inbound(inbound_msg)) = msg.payload {
            // Each Inbound runs its own turn concurrently -- this loop's
            // only job is reading the next frame off the wire, never
            // blocking on one turn's completion before the next Inbound
            // (possibly for a different conversation) can start.
            tokio::spawn(handle_inbound(
                registry.clone(),
                deps.clone(),
                sink.clone(),
                instance_id.clone(),
                inbound_msg,
            ));
        }
        // Ack/Error: read and discarded, matching Task 1's original scope.
    }
    registry.disconnect(&instance_id);
}

/// Architecture §7 steps 1-4: resolve the principal from the channel-native
/// identity, load-or-create the conversation, then hand off to `run_turn`
/// for steps 5-10. A principal with no linked `identity` row, or a
/// conversation the store fails to load/create, ends the turn with an
/// error delivered straight to the channel -- never a silent drop -- but
/// neither ever reaches `run_turn` (there is no `TurnContext` to give it
/// yet), so both are reported directly through the registry instead of
/// through `sink`.
async fn handle_inbound(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    instance_id: String,
    inbound: Inbound,
) {
    let turn_id = uuid::Uuid::new_v4().to_string();

    let provider = format!("channel:{instance_id}");
    let principal =
        match kubeclaw_store::resolve_principal(&deps.pool, &provider, &inbound.native_identity)
            .await
        {
            Ok(Some(p)) => p,
            Ok(None) => {
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    &format!(
                        "no identity is linked for '{}' on this channel instance",
                        inbound.native_identity
                    ),
                );
                return;
            }
            Err(e) => {
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    &format!("looking up identity: {e}"),
                );
                return;
            }
        };

    let conversation = match kubeclaw_store::conversation::load_or_create_conversation(
        &deps.pool,
        &instance_id,
        &inbound.conversation_ref,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            reject(
                &registry,
                &instance_id,
                &turn_id,
                &format!("loading conversation: {e}"),
            );
            return;
        }
    };

    // Only from here on does this turn_id exist as far as `sink` is
    // concerned -- bound immediately before the only call that can ever
    // produce a `send_start`/`send_chunk`/`send_end` for it.
    sink.bind_turn(&turn_id, &instance_id);
    let ctx = TurnContext {
        conversation,
        principal,
        channel_instance: instance_id,
        conversation_ref: inbound.conversation_ref,
        turn_id: TurnId(turn_id),
    };
    if let Err(e) = run_turn(&deps, ctx, Some(inbound.text)).await {
        // `run_turn` itself only ever returns Err if `send_end` (its own
        // terminal step) failed to send -- the turn's own outcome, success
        // or failure, was already delivered before this point.
        tracing::error!(error = %e, "run_turn's own terminal delivery failed");
    }
}

/// Delivers a bare `OutboundEnd` carrying `message` as an error, for the
/// two failure paths above that occur before a `TurnContext` (and thus
/// `run_turn`'s own error handling) exists at all.
fn reject(registry: &ConnectionRegistry, instance_id: &str, turn_id: &str, message: &str) {
    registry.route_end(
        instance_id,
        OutboundEnd {
            turn_id: turn_id.to_string(),
            text: String::new(),
            attachments: vec![],
            error: Some(WireError {
                code: "turn_setup_failed".to_string(),
                message: message.to_string(),
            }),
        },
    );
}

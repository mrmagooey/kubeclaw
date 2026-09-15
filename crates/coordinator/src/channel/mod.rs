pub mod auth;
pub mod registry;
pub mod sink;

use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::FutureExt;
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
///
/// Task 10 fix: this is one of three `tokio::spawn` sites with no panic
/// handling. A panic here would otherwise silently end this connection's
/// read loop while the gRPC port stays up (a k8s liveness probe would keep
/// reporting healthy) with no log line explaining why. There is no turn
/// bound to any `OutboundSink` at this level -- that only happens inside
/// `handle_inbound` below -- so recovering and logging loudly is the whole
/// fix; there is nothing else to release.
async fn handle_connection(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    credential: String,
    inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
) {
    if let Err(panic) = AssertUnwindSafe(handle_connection_body(
        registry, deps, sink, credential, inbound, tx,
    ))
    .catch_unwind()
    .await
    {
        tracing::error!(
            panic = %crate::panic_message(&*panic),
            "PANIC in handle_connection -- recovered; connection dropped. \
             This is an operational emergency: investigate the root cause."
        );
    }
}

async fn handle_connection_body(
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
///
/// Task 10 fix: wrapped in `catch_unwind`. If a panic happens after
/// `sink.bind_turn` but before `run_turn` sends its `OutboundEnd`, the
/// adapter would otherwise get no `OutboundStart`, no `OutboundEnd` and no
/// error -- it would simply wait forever, which is exactly the "silent
/// drop" this codebase's design forbids. `bound` records whether
/// `bind_turn` was reached before the panic; if so, this releases the
/// adapter with a terminal error itself, in the same
/// `turn_error`/`turn_setup_failed` wire shape `sink.rs` already uses.
async fn handle_inbound(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    instance_id: String,
    inbound: Inbound,
) {
    let turn_id = uuid::Uuid::new_v4().to_string();
    let bound = Arc::new(AtomicBool::new(false));

    let result = AssertUnwindSafe(handle_inbound_body(
        registry,
        deps,
        sink.clone(),
        instance_id.clone(),
        inbound,
        turn_id.clone(),
        bound.clone(),
    ))
    .catch_unwind()
    .await;

    if let Err(panic) = result {
        let message = crate::panic_message(&*panic);
        tracing::error!(
            turn_id = %turn_id,
            instance_id = %instance_id,
            panic = %message,
            "PANIC in handle_inbound -- recovered; this is an operational emergency: investigate the root cause."
        );
        if bound.load(Ordering::SeqCst) {
            // Generic on the wire, detail in the log above -- the same rule
            // `run_turn` and the identity/conversation failure paths follow,
            // and that `broker::proxy`'s `opaque_error` enforces. A panic
            // payload is arbitrary internal text (file paths, struct
            // contents, assertion messages) and is exactly the kind of
            // reconnaissance material that must not reach a party outside
            // the coordinator.
            let _ = sink
                .send_end(&turn_id, "", Some("internal error".to_string()))
                .await;
        }
    }
}

async fn handle_inbound_body(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    instance_id: String,
    inbound: Inbound,
    turn_id: String,
    bound: Arc<AtomicBool>,
) {
    // FAIL-CLOSED PLACEHOLDER for unimplemented signature verification.
    //
    // Architecture spec §7 step 2 requires that when a channel's manifest
    // sets `verified_identity`, the coordinator verify the `Inbound`'s
    // `signed_payload` before trusting `native_identity`. That verification
    // DOES NOT EXIST: `signed_payload` is read nowhere in this crate, and
    // until this guard `verified_identity` was read nowhere either -- it was
    // written by the fixture seeder and consulted by nothing. An operator who
    // set it would therefore have got exactly no verification, silently,
    // while believing identities were being checked.
    //
    // Refusing the turn is the only honest behaviour available: the channel
    // is asserting "trust my claim about which user this is, I have signed
    // it", and the coordinator cannot check that signature. Accepting it
    // would let an authenticated adapter assert any `native_identity` linked
    // to its instance -- bounded by the channel's RBAC ceiling, but
    // unverified within it.
    //
    // The correct fix is to implement the verification, deferred to M2c when
    // Slack and Signal bring real signing schemes to validate against. See
    // the accepted-risks section of the M2a spec. Remove this guard as part
    // of that work -- not before.
    match kubeclaw_store::channel_requires_verified_identity(&deps.pool, &instance_id).await {
        Ok(true) => {
            tracing::error!(
                instance_id = %instance_id,
                "REFUSING TURN: this channel's manifest sets verified_identity=true, but \
                 signed_payload verification is NOT IMPLEMENTED (M2a accepted risk, deferred \
                 to M2c). This turn is being refused deliberately, fail-closed -- it is not a \
                 transient error. Either implement verification or set verified_identity=false \
                 for this channel type, understanding that its identity claims are then \
                 unverified."
            );
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "this channel requires verified identity, which is not available",
            );
            return;
        }
        Ok(false) => {}
        Err(e) => {
            // Fail closed here too: if we cannot determine whether this
            // channel demands verification, we must not assume it doesn't.
            tracing::error!(
                error = %e,
                instance_id = %instance_id,
                "could not determine whether this channel requires verified identity; \
                 refusing the turn rather than assuming it does not"
            );
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "this channel requires verified identity, which is not available",
            );
            return;
        }
    }

    let provider = format!("channel:{instance_id}");
    let principal = match kubeclaw_store::resolve_principal(
        &deps.pool,
        &provider,
        &inbound.native_identity,
    )
    .await
    {
        Ok(Some(p)) => p,
        // Architecture §4.2 and §7 step 3: an unresolved identity is not a
        // rejection, it is the built-in anonymous principal -- "a
        // conversation and zero tools". `ANONYMOUS_PRINCIPAL` is a real
        // seeded `user` row with zero grants (migration
        // 0010_anonymous_principal.sql), so the turn proceeds exactly like
        // any other principal's; RBAC's grants∩ceiling intersection alone
        // is what leaves it with no visible tools, with no special case
        // here. This does NOT bypass the verified_identity guard above,
        // which runs first and unconditionally refuses the turn for any
        // channel demanding verification -- anonymous fallback only
        // applies once that guard has already let the turn through.
        Ok(None) => kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
        Err(e) => {
            // Task 10 fix: log the real error (may contain query/schema
            // fragments) but never put it on the wire to a party
            // outside the coordinator -- send a generic, stable message
            // instead.
            tracing::error!(error = %e, instance_id = %instance_id, "looking up identity failed");
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "looking up identity failed",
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
            // Same reasoning as the identity-lookup error above: full
            // detail to the log, a generic message on the wire.
            tracing::error!(error = %e, instance_id = %instance_id, "loading conversation failed");
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "loading conversation failed",
            );
            return;
        }
    };

    // Only from here on does this turn_id exist as far as `sink` is
    // concerned -- bound immediately before the only call that can ever
    // produce a `send_start`/`send_chunk`/`send_end` for it. `bound` is
    // set in lockstep so `handle_inbound`'s panic handler above knows
    // whether it needs to release this turn itself.
    sink.bind_turn(&turn_id, &instance_id);
    bound.store(true, Ordering::SeqCst);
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

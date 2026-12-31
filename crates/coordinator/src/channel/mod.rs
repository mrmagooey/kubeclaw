mod admit;
pub mod approval_cmd;
pub mod auth;
pub mod delete;
mod device;
pub(crate) use device::valid_native;
pub mod gate;
pub mod history;
mod inbound_prep;
mod inflight;
pub mod outbound_route;
pub mod outbox;
pub mod output;
pub mod presence;
pub mod registry;
pub mod session_watch;
pub mod sink;

use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload, channel_service_server::ChannelService, AttachmentRef,
    ChannelMsg, Control, CoordinatorMsg, HistoryRequest, HistoryResponse, Inbound, Limits,
    MessageRetracted, Registered,
};
use registry::ConnectionRegistry;

/// Per-session bound on concurrently processed `Ack` frames (#155).
const MAX_ACKS_IN_FLIGHT: usize = 32;
use sink::RegistryOutboundSink;
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

use crate::ids::TurnId;
use crate::turn::control::{Canceller, Denied, Owner, SlotGuard, SlotKey};
use crate::turn::{
    audit_turn_cancel, run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps,
    TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE,
};

pub type SessionStream =
    Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

/// The code every setup failure has always carried (verification, dedupe store, conversation).
pub const SETUP_FAILED_CODE: &str = "turn_setup_failed";
/// Identity refusal codes (issue #25, Decision 18). `identity_expired`: the token's `exp` passed (sign in again).
pub const IDENTITY_EXPIRED_CODE: &str = "identity_expired";
pub const IDENTITY_EXPIRED_MESSAGE: &str = "your sign-in has expired; sign in again";
/// The credential was refused: bad signature/claims, unknown/unlinked or DISABLED user (disabled is folded in so status never leaks).
pub const IDENTITY_INVALID_CODE: &str = "identity_invalid";
pub const IDENTITY_INVALID_MESSAGE: &str = "identity could not be verified";
/// Operator-side: no verifier, JWKS/verify endpoint failure, identity or dedupe store failure. The user did nothing wrong.
pub const IDENTITY_UNAVAILABLE_CODE: &str = "identity_unavailable";
pub const IDENTITY_UNAVAILABLE_MESSAGE: &str =
    "identity verification is temporarily unavailable; try again later";

/// Why `verify_inbound` refused; decides the wire code (Decision 18). The cause went to the log at the failure site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifyError {
    Expired,
    /// Carries the fixed wire text (a few scheme-local refusals keep their own).
    Invalid(&'static str),
    Unavailable,
}

impl VerifyError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Expired => IDENTITY_EXPIRED_CODE,
            Self::Invalid(_) => IDENTITY_INVALID_CODE,
            Self::Unavailable => IDENTITY_UNAVAILABLE_CODE,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Expired => IDENTITY_EXPIRED_MESSAGE,
            Self::Invalid(m) => m,
            Self::Unavailable => IDENTITY_UNAVAILABLE_MESSAGE,
        }
    }
}

impl From<crate::auth::OidcVerifyError> for VerifyError {
    fn from(e: crate::auth::OidcVerifyError) -> Self {
        use crate::auth::OidcVerifyError as E;
        match e {
            E::Expired(_) => Self::Expired,
            E::Invalid(_) => Self::Invalid(IDENTITY_INVALID_MESSAGE),
            E::Unavailable(_) => Self::Unavailable,
        }
    }
}

impl From<crate::auth::MatrixVerifyError> for VerifyError {
    fn from(e: crate::auth::MatrixVerifyError) -> Self {
        use crate::auth::MatrixVerifyError as E;
        match e {
            E::Invalid(_) => Self::Invalid(IDENTITY_INVALID_MESSAGE),
            E::Unavailable(_) => Self::Unavailable,
        }
    }
}

impl From<&crate::auth::signed_webhook::SignedWebhookReject> for VerifyError {
    fn from(r: &crate::auth::signed_webhook::SignedWebhookReject) -> Self {
        use crate::auth::signed_webhook::SignedWebhookReject as R;
        match r {
            // Operator-side: a misconfigured instance, no verify URL, or the broker verify call failed.
            R::ConfigInvalid(_) | R::BrokerVerifyFailed(_) => Self::Unavailable,
            // Exhaustive on purpose: a new reject variant must be classed here, never defaulted to the user's fault.
            R::BodyTooLarge
            | R::TooManyHeaders
            | R::HeadersTooLarge
            | R::MissingHeader(_)
            | R::NotJson
            | R::BadTimestamp
            | R::Skew
            | R::NamespaceMismatch
            | R::GuardFailed(_)
            | R::AttachmentsNotSupported
            | R::MissingPointer(_)
            | R::PointerNotString(_)
            | R::ConversationMismatch
            | R::SignatureInvalid => Self::Invalid(IDENTITY_INVALID_MESSAGE),
        }
    }
}
/// Largest `Inbound.text`, in UTF-8 bytes (checked when `control` is NONE). Advertised in `Registered.limits`.
pub const MAX_INBOUND_TEXT_BYTES: usize = 262_144;
/// Largest `conversation_ref`, in bytes. Advertised in `Registered.limits`.
pub const MAX_CONVERSATION_REF_BYTES: usize = 512;
/// The decode ceiling for one gRPC message on the channel stream (tonic's own default is 4 MiB; stated here so it is a constant).
/// An oversized frame ends the stream with `OutOfRange` before it reaches admission.
pub const MAX_INBOUND_FRAME_BYTES: usize = 1024 * 1024;
pub const MESSAGE_TOO_LARGE_CODE: &str = "message_too_large";
pub const INVALID_CONVERSATION_REF_CODE: &str = "invalid_conversation_ref";

/// The channel service wrapped with the explicit frame ceiling; the one way the server is built.
pub fn channel_server<S: kubeclaw_proto::channel::channel_service_server::ChannelService>(
    service: S,
) -> kubeclaw_proto::channel::channel_service_server::ChannelServiceServer<S> {
    kubeclaw_proto::channel::channel_service_server::ChannelServiceServer::new(service)
        .max_decoding_message_size(MAX_INBOUND_FRAME_BYTES)
}

/// What an adapter is told when its inbound stream failed. Fixed texts only: the original error is logged, never
/// forwarded. A frame over the decode limit is `OutOfRange`; a protobuf decode failure (tonic reports it as
/// `Internal` with prost's "failed to decode Protobuf message" text) is `InvalidArgument`; anything else (peer
/// reset, cancel, transport) forwards nothing.
pub(crate) fn forwardable_stream_error(status: &Status) -> Option<Status> {
    match status.code() {
        tonic::Code::OutOfRange => Some(Status::out_of_range(format!(
            "inbound frame is over the {MAX_INBOUND_FRAME_BYTES} byte (1 MiB) limit"
        ))),
        tonic::Code::Internal
            if status
                .message()
                .starts_with("failed to decode Protobuf message") =>
        {
            Some(Status::invalid_argument("malformed inbound frame"))
        }
        _ => None,
    }
}

/// `conversation_ref` must be 1..=MAX bytes with no NUL (Postgres TEXT rejects NUL). `Err` carries the wire message.
pub(crate) fn check_conversation_ref(conversation_ref: &str) -> Result<(), String> {
    if conversation_ref.is_empty()
        || conversation_ref.len() > MAX_CONVERSATION_REF_BYTES
        || conversation_ref.contains('\0')
    {
        return Err(format!(
            "conversation_ref must be 1 to {MAX_CONVERSATION_REF_BYTES} bytes with no NUL character"
        ));
    }
    Ok(())
}

/// `Inbound.text` must be at most MAX bytes (UTF-8 bytes, not characters). `Err` carries the wire message.
pub(crate) fn check_inbound_text(text: &str) -> Result<(), String> {
    if text.len() > MAX_INBOUND_TEXT_BYTES {
        return Err(format!(
            "message text is over the {MAX_INBOUND_TEXT_BYTES} byte limit"
        ));
    }
    Ok(())
}

pub const INVALID_NATIVE_IDENTITY_CODE: &str = "invalid_native_identity";

/// `Inbound.native_identity` is adapter-supplied and, on `none`/`adapter_attested`, unverified, so a non-empty value is bounded
/// (at most 256 characters, no control character). EMPTY is not judged here (it keeps whatever behaviour each scheme already gave
/// it), and `oidc_jwt`/`matrix_event`/`signed_webhook` never read the field for identity, so they are not checked. `Err` carries the wire message.
pub(crate) fn check_native_identity(
    verification: kubeclaw_store::Verification,
    native_identity: &str,
) -> Result<(), String> {
    let weak = matches!(
        verification,
        kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested
    );
    if weak
        && !native_identity.is_empty()
        && (native_identity.chars().count() > device::MAX_NATIVE_IDENTITY_CHARS
            || native_identity.chars().any(char::is_control))
    {
        return Err(format!(
            "native_identity must be at most {} characters with no control character",
            device::MAX_NATIVE_IDENTITY_CHARS
        ));
    }
    Ok(())
}

/// The size/shape refusal for one Inbound, decided from the frame alone: before any lookup, broker call or write, so
/// it is identical for every caller (no oracle). Text is ignored on a CANCEL, APPROVE and DENY, so it is not limited there.
fn limit_refusal(inbound: &Inbound, control: Control) -> Option<Admit> {
    if let Err(m) = check_conversation_ref(&inbound.conversation_ref) {
        return Some(Admit::refuse(INVALID_CONVERSATION_REF_CODE, &m));
    }
    if !matches!(control, Control::Cancel | Control::Approve | Control::Deny) {
        if let Err(m) = check_inbound_text(&inbound.text) {
            return Some(Admit::refuse(MESSAGE_TOO_LARGE_CODE, &m));
        }
    }
    None
}
pub const CONVERSATION_BUSY_CODE: &str = "conversation_busy";
pub const CONVERSATION_BUSY_MESSAGE: &str = "this conversation has too many pending messages; wait for the current turn to finish and try again";
/// The wire text when one message's PREPARE phase exceeded `TurnControl::prepare_timeout`.
pub const SETUP_TIMED_OUT_MESSAGE: &str = "setting up this turn took too long";
pub const DUPLICATE_DELIVERY_CODE: &str = "duplicate_delivery";
pub const DUPLICATE_DELIVERY_MESSAGE: &str = "duplicate delivery ignored";
const NO_PENDING_APPROVAL_CODE: &str = "no_pending_approval";
const NO_PENDING_APPROVAL_MESSAGE: &str = "No pending approval matches that code.";
const APPROVAL_USAGE_CODE: &str = "approval_usage";
const APPROVAL_USAGE_MESSAGE: &str = "Usage: /approve <code> or /deny <code>";
pub const APPROVAL_CONTROL_NOT_SUPPORTED_CODE: &str = "approval_control_not_supported";
pub const APPROVAL_CONTROL_NOT_SUPPORTED_MESSAGE: &str =
    "approval controls are not available on this channel; reply with /approve or /deny";
const APPROVED_ACK: &str = "Approved.";
const DENIED_ACK: &str = "Denied.";
pub const NOTHING_TO_CANCEL_CODE: &str = "nothing_to_cancel";
pub const NOTHING_TO_CANCEL_MESSAGE: &str = "there is nothing to cancel";
/// S1 (#51): the conversation is owned by a different principal. The text never names the owner and is the same whatever the reason.
pub const CONVERSATION_NOT_OWNED_CODE: &str = "conversation_not_owned";
pub const CONVERSATION_NOT_OWNED_MESSAGE: &str = "this conversation belongs to another user";

/// D7: only a verified oidc_jwt Inbound that is not a GROUP may claim a NEW conversation. Exhaustive on purpose.
fn may_claim(verification: kubeclaw_store::Verification, raw_kind: i32) -> bool {
    match verification {
        kubeclaw_store::Verification::OidcJwt => {
            raw_kind != kubeclaw_proto::channel::ConversationKind::Group as i32
        }
        kubeclaw_store::Verification::None
        | kubeclaw_store::Verification::AdapterAttested
        | kubeclaw_store::Verification::MatrixEvent
        | kubeclaw_store::Verification::SignedWebhook => false,
    }
}
pub const UNSUPPORTED_CONTROL_CODE: &str = "unsupported_control";
pub const UNSUPPORTED_CONTROL_MESSAGE: &str = "unsupported control request";
pub const CANCEL_NOT_SUPPORTED_CODE: &str = "cancel_not_supported";
pub const CANCEL_NOT_SUPPORTED_MESSAGE: &str = "cancel is not available on this channel";
/// A queued message whose admitting channel credential was revoked/rotated before it got its
/// turn (G5a final review): it is ended, never run.
pub const SESSION_REVOKED_CODE: &str = "session_revoked";
pub const SESSION_REVOKED_MESSAGE: &str =
    "the channel credential that sent this message was revoked";
pub const LINK_CODE_REFUSED_CODE: &str = "link_code_refused";
pub const LINK_CODE_REFUSED_MESSAGE: &str = crate::identity_link::LINK_CODE_REFUSED_MESSAGE;
pub const LINK_CODE_BURNED_CODE: &str = "link_code_burned";
pub const LINK_CODE_BURNED_MESSAGE: &str = crate::identity_link::LINK_CODE_BURNED_MESSAGE;
/// A non-DIRECT message on an `adapter_attested` instance ends with this (spec section 10, `dm_only`).
pub const GROUP_TOOLS_DISABLED_CODE: &str = "group_tools_disabled";
pub const GROUP_TOOLS_DISABLED_MESSAGE: &str =
    "this bot does not run in group conversations; send it a direct message";
/// A queued message ends with this when its sender's device identity was flagged `needs_relink` while it waited (G7).
pub const IDENTITY_NEEDS_RELINK_CODE: &str = "identity_needs_relink";
pub const IDENTITY_NEEDS_RELINK_MESSAGE: &str =
    "this account's device identity changed and must be re-linked";
/// The success ack of a CANCEL: a plain End, no error.
pub const CANCEL_ACK_TEXT: &str = "cancelled";
/// Every refused `/secret` command ends with this code (spec 5.2); the text is coordinator-authored and never contains the value.
pub const SECRET_REFUSED_CODE: &str = "secret_refused";
/// Every refused `/forget-me` or `ERASE ME` ends with this code (data governance 8.2); the text is one of the fixed `self_erase` refusals.
pub const SELF_ERASE_REFUSED_CODE: &str = "self_erase_refused";

/// The in-chat commands a session may run beyond the model: `/secret` storage and `/forget-me` self-erasure.
#[derive(Clone)]
struct ChatCommands {
    secret_chat: Option<Arc<crate::secrets::chat::SecretChat>>,
    self_erase: Option<Arc<crate::self_erase::SelfErase>>,
}

pub struct ChannelServiceImpl {
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    /// `None` = `/secret` is still intercepted but answers "not configured".
    secret_chat: Option<Arc<crate::secrets::chat::SecretChat>>,
    /// `None` = `/forget-me` is still intercepted but refused as not enabled.
    self_erase: Option<Arc<crate::self_erase::SelfErase>>,
    delete_busy_wait: std::time::Duration,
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
        // #155: ends of `acks` instances are stored through this pool and redelivered when an `acks` session attaches.
        sink.set_pool(deps.pool.clone());
        sink.set_live_turns(deps.live_turns.clone());
        outbox::wire(&registry, deps.pool.clone());
        ChannelServiceImpl {
            registry,
            deps,
            sink,
            secret_chat: None,
            self_erase: None,
            delete_busy_wait: delete::DEFAULT_BUSY_WAIT,
        }
    }

    /// Overrides how long `DeleteConversation` waits for the conversation's turn slot (tests only in practice).
    pub fn with_delete_busy_wait(mut self, wait: std::time::Duration) -> Self {
        self.delete_busy_wait = wait;
        self
    }

    /// Enables `/secret` storage (spec 5.2). Without it the command is consumed and refused.
    pub fn with_secret_chat(mut self, chat: Arc<crate::secrets::chat::SecretChat>) -> Self {
        self.secret_chat = Some(chat);
        self
    }

    /// Wires user self-erasure (`KUBECLAW_SELF_ERASE`, data governance part C). Without it `/forget-me` is consumed and refused as disabled.
    pub fn with_self_erase(mut self, cfg: crate::self_erase::SelfErase) -> Self {
        self.self_erase = Some(Arc::new(cfg));
        self
    }
}

#[tonic::async_trait]
impl ChannelService for ChannelServiceImpl {
    type SessionStream = SessionStream;

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        // A draining replica takes no new stream (HA-D22): the adapter reconnects elsewhere.
        if self.deps.turn_control.is_draining() {
            return Err(Status::unavailable("draining"));
        }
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
            ChatCommands { secret_chat: self.secret_chat.clone(), self_erase: self.self_erase.clone() },
        ));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn history(
        &self,
        request: Request<HistoryRequest>,
    ) -> Result<Response<HistoryResponse>, Status> {
        history::history(&self.deps.pool, &self.registry, request).await
    }

    async fn delete_conversation(
        &self,
        request: Request<kubeclaw_proto::channel::DeleteConversationRequest>,
    ) -> Result<Response<kubeclaw_proto::channel::DeleteConversationResponse>, Status> {
        delete::delete_conversation(&self.deps, self.delete_busy_wait, request).await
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
    chat: ChatCommands,
) {
    if let Err(panic) = AssertUnwindSafe(handle_connection_body(
        registry,
        deps,
        sink,
        credential,
        inbound,
        tx,
        chat,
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

/// (Review follow-up) The three outcomes `handle_connection_body`'s
/// post-attach credential re-check must act on, split out as a pure
/// function of `auth::verified_hash_still_current`'s own result -- so a
/// unit test can drive all three inputs (including `Err`, which needs no
/// live Postgres connection to fail on demand) without the fail-open
/// mutation this exists to catch ever compiling silently back in.
#[derive(Debug, PartialEq, Eq)]
enum PostAttachDecision {
    /// `Ok(true)`: the session's already-verified hash is still current --
    /// keep it running.
    Keep,
    /// `Ok(false)`: the credential was rotated or deleted before this
    /// session finished attaching.
    RevokeStale,
    /// `Err`: the re-check query itself failed. A different reason from
    /// `RevokeStale` -- logged distinctly by the caller -- but still
    /// fail-closed, never `Keep`.
    RevokeDbError,
}

fn post_attach_decision(result: &anyhow::Result<bool>) -> PostAttachDecision {
    match result {
        Ok(true) => PostAttachDecision::Keep,
        Ok(false) => PostAttachDecision::RevokeStale,
        Err(_) => PostAttachDecision::RevokeDbError,
    }
}

/// Ends the session's registry presence on EVERY exit path -- normal
/// return, early return, panic (recovered by `handle_connection`'s
/// `catch_unwind`) or the future being dropped/aborted at an await.
/// `disconnect` is idempotent and token-aware, so this is always safe.
struct SessionGuard {
    registry: Arc<ConnectionRegistry>,
    instance_id: String,
    token: Arc<tokio_util::sync::CancellationToken>,
    local: registry::SessionId,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.registry.disconnect(&self.instance_id, &self.token);
        if let Some(presence) = self.registry.presence() {
            presence.unregister(self.local);
        }
    }
}

/// Builds the `Registered` acknowledgement for a Register whose credential already verified,
/// or the refusal status. Fails closed: an instance or verification scheme that cannot be read
/// is an `internal` error, never a default.
async fn registered_frame(
    pool: &sqlx::PgPool,
    instance_id: &str,
    channel_type: &str,
    features: kubeclaw_proto::channel::Features,
    ceiling: usize,
) -> Result<(CoordinatorMsg, kubeclaw_proto::channel::Features), Status> {
    let instance = match kubeclaw_store::registry::get_channel_instance(pool, instance_id).await {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            tracing::warn!(instance_id = %instance_id, "rejecting Session: channel instance vanished");
            return Err(Status::unauthenticated(
                "credential did not match this channel instance",
            ));
        }
        Err(e) => {
            tracing::error!(error = %e, "channel instance lookup failed");
            return Err(Status::internal("channel instance lookup failed"));
        }
    };
    if instance.type_ != channel_type {
        tracing::warn!(
            instance_id = %instance_id,
            expected = %instance.type_,
            got = %channel_type,
            "rejecting Session: Register.channel_type does not match the instance's type"
        );
        return Err(Status::failed_precondition(format!(
            "channel_type mismatch: instance {instance_id:?} is of type {:?}, Register said {channel_type:?}",
            instance.type_
        )));
    }
    let verification = match kubeclaw_store::channel_verification(pool, instance_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "could not determine the channel's verification scheme");
            return Err(Status::internal("channel verification lookup failed"));
        }
    };
    // Clamped once and stored on the session (`features_for`): the DECLARED output fields stay as declared, because the effective
    // reply mode and tool activity are re-resolved every turn from the instance's current `output` (`output::turn_output`).
    let features = effective_features(features, verification);
    // What `Registered` advertises: the same, plus the effective reply mode and tool activity at this moment (informational).
    let echoed = output::echo_features(features, &instance.output, verification);
    Ok((
        build_registered(
            instance_id,
            verification.as_db_str(),
            echoed,
            &instance.config,
            ceiling,
        ),
        features,
    ))
}

/// The features stored on the session: what the adapter declared, minus `approvals` where the scheme does not cover
/// `Inbound.control` (docs/specs/2026-11-20-v2-structured-approvals.md, 3 and 4.4). Every other field is unchanged, including
/// `reply_mode` and `tool_activity` as DECLARED (the effective values are `output::effective_output`'s, per turn).
/// `roster` is likewise echoed as declared: whether a report is accepted is judged per frame (`activity::roster::handle_report`),
/// so a `not_attested` instance stays distinguishable from a session that never declared it.
fn effective_features(
    declared: kubeclaw_proto::channel::Features,
    verification: kubeclaw_store::Verification,
) -> kubeclaw_proto::channel::Features {
    kubeclaw_proto::channel::Features {
        approvals: declared.approvals && approval_control_covered(verification),
        ..declared
    }
}

/// The pure part of `registered_frame`: the session terms the coordinator tells the adapter about.
fn build_registered(
    instance_id: &str,
    verification: &str,
    features: kubeclaw_proto::channel::Features,
    config: &serde_json::Value,
    ceiling: usize,
) -> CoordinatorMsg {
    CoordinatorMsg {
        payload: Some(
            kubeclaw_proto::channel::coordinator_msg::Payload::Registered(Registered {
                instance_id: instance_id.to_string(),
                verification: verification.to_string(),
                effective_features: Some(features),
                limits: Some(Limits {
                    max_attachment_bytes: ceiling as u32,
                    max_pending_per_conversation: crate::turn::control::MAX_QUEUED_PER_KEY as u32,
                    outbound_buffer_frames: registry::MAX_PENDING_PER_INSTANCE as u32,
                    max_inbound_text_bytes: MAX_INBOUND_TEXT_BYTES as u32,
                    max_conversation_ref_bytes: MAX_CONVERSATION_REF_BYTES as u32,
                }),
                server_version: env!("CARGO_PKG_VERSION").to_string(),
                config_json: config.to_string(),
            }),
        ),
    }
}

/// #155: stores the `acks` value this Register declared (latest wins) and updates the in-memory copy. Flipping true to
/// false expires the instance's pending stored ends (never sent to a non-`acks` session) unless an `acks` session is still
/// live. `false` = the flag
/// could not be stored and the session must not attach.
async fn record_acks(
    pool: &sqlx::PgPool,
    registry: &ConnectionRegistry,
    instance_id: &str,
    declared: bool,
) -> bool {
    // The previous value comes from the database (the same statement that writes the new one), not the cache.
    let previous =
        match kubeclaw_store::registry::set_acks_returning_previous(pool, instance_id, declared).await
        {
            Ok(previous) => previous,
            Err(e) => {
                tracing::error!(error = %e, instance_id, "recording the declared acks flag failed");
                return false;
            }
        };
    if previous.is_none() {
        tracing::debug!(instance_id, "acks flag not recorded: no such channel instance row");
    }
    registry.set_instance_acks(instance_id, declared);
    if !declared && previous == Some(true) {
        if registry.has_acks_session(instance_id) {
            // Rolling upgrade: an old replica reconnecting must not discard rows a new replica will deliver.
            tracing::info!(
                instance_id,
                "adapter registered without acks while an acks session is live: keeping its stored ends"
            );
            return true;
        }
        match kubeclaw_store::channel_outbound::expire_instance(pool, instance_id).await {
            Ok(0) => {}
            Ok(n) => {
                crate::outbox_metrics::note_gave_up("channel_outbound", n);
                tracing::warn!(
                    instance_id,
                    expired = n,
                    "adapter registered without acks: expired its stored undelivered ends"
                )
            }
            Err(e) => {
                tracing::warn!(error = %e, instance_id, "expiring stored ends after acks was dropped failed")
            }
        }
    }
    true
}

async fn handle_connection_body(
    registry: Arc<ConnectionRegistry>,
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    credential: String,
    mut inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
    chat: ChatCommands,
) {
    let ChatCommands { secret_chat, self_erase } = chat;
    let (instance_id, cancel, verified_hash, session_id) = match inbound.next().await {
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
                    // A rejected credential must not look like a clean
                    // disconnect on the wire: a plain `return` here drops
                    // `tx`, which closes the client's stream with an `Ok`
                    // status. Every reconnect loop in this codebase (and
                    // any real operator's own adapter) treats a clean
                    // close as "reconnect immediately", which turns a
                    // standing credential mismatch into a permanent
                    // 500ms-interval hot loop against this coordinator
                    // instead of the caller backing off. Sending an
                    // explicit `Err` status first is what lets the other
                    // end tell "rejected" apart from "dropped".
                    let _ = tx
                        .send(Err(Status::unauthenticated(
                            "credential did not match this channel instance",
                        )))
                        .await;
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "credential verification query failed");
                    let _ = tx
                        .send(Err(Status::internal("credential verification failed")))
                        .await;
                    return;
                }
            }
            // W2 fix round 1 (review follow-up): the EXACT value
            // `verify_channel_credential` just compared `credential`
            // against, recomputed here rather than threaded back out of
            // that call -- `registry::hash_credential` is pure and cheap,
            // and this keeps `verify_channel_credential`'s own signature
            // (bool) unchanged. `ConnectionRegistry::revoke`'s doc comment
            // explains why keying on this hash, not on token identity, is
            // what closes the verify-then-attach race.
            let verified_hash = kubeclaw_store::registry::hash_credential(&credential);
            // Checked only AFTER the credential matched, so an unauthenticated
            // caller cannot probe an instance's type or config.
            let declared = register.features.unwrap_or_default();
            let (registered, features) = match registered_frame(
                &deps.pool,
                &register.instance_id,
                &register.channel_type,
                declared,
                deps.large_attachment_max_bytes,
            )
            .await
            {
                Ok(frame) => frame,
                Err(status) => {
                    let _ = tx.send(Err(status)).await;
                    return;
                }
            };
            if !record_acks(&deps.pool, &registry, &register.instance_id, features.acks).await {
                let _ = tx
                    .send(Err(Status::internal("channel registration failed")))
                    .await;
                return;
            }
            tracing::info!(
                instance_id = %register.instance_id,
                version = %register.version,
                "channel adapter attaching"
            );
            // Sent before `attach`, which drains buffered outbound frames onto `tx`:
            // `Registered` must be the first frame the adapter sees.
            // A peer that already hung up is not an error here: it still attaches, then its
            // session ends on the next read, exactly as before `Registered` existed.
            let _ = tx.send(Ok(registered)).await;
            let Some((token, session_id)) =
                presence::attach_registered(&registry, &tx, &register.instance_id, features, &verified_hash).await
            else {
                return;
            };
            (register.instance_id, token, verified_hash, session_id)
        }
        _ => {
            // Not a bare `return`: that would drop `tx` and close the stream with an `Ok`
            // status, which reconnect loops treat as "retry immediately" (see above).
            tracing::warn!("rejecting Session: first frame was not Register");
            let _ = tx
                .send(Err(Status::invalid_argument(
                    "first frame must be Register",
                )))
                .await;
            return;
        }
    };

    let _session_guard = SessionGuard {
        registry: registry.clone(),
        instance_id: instance_id.clone(),
        token: cancel.clone(),
        local: session_id,
    };

    // W2 fix round 2 (review follow-up): closes the ordering gap where
    // this session's `attach` above lands AFTER a rotate/delete already
    // committed AND already called `revoke` -- which, finding nothing
    // attached yet, cancelled nothing, so this session would otherwise
    // never see any revoke for the rest of its life. Attach FIRST (above),
    // THEN re-check: if the rotate's own `revoke` instead runs strictly
    // after this attach, it will find and cancel this session by hash (the
    // `select!` below handles that); this check is only for the
    // complementary ordering, where `revoke` already ran and found no one
    // home.
    let recheck = auth::verified_hash_still_current(&deps.pool, &instance_id, &verified_hash).await;
    match post_attach_decision(&recheck) {
        PostAttachDecision::Keep => {}
        PostAttachDecision::RevokeStale => {
            tracing::warn!(
                instance_id = %instance_id,
                "self-revoking a Session whose credential was already rotated or deleted before \
                 it finished attaching"
            );
            registry.revoke_self(&instance_id, &verified_hash, "stale_on_attach");
            let _ = tx
                .send(Err(Status::unauthenticated(
                    "credential did not match this channel instance",
                )))
                .await;
            return;
        }
        PostAttachDecision::RevokeDbError => {
            // Distinct from `RevokeStale` above (review follow-up): this
            // is a DB error, not proof the credential actually rotated or
            // was deleted -- a transient Postgres blip must not be logged
            // as "already rotated". The session still self-revokes on
            // either outcome, so this stays fail-closed.
            tracing::error!(
                error = %recheck.as_ref().unwrap_err(),
                instance_id = %instance_id,
                "post-attach credential re-check failed; failing closed"
            );
            registry.revoke_self(&instance_id, &verified_hash, "recheck_query_failed");
            let _ = tx
                .send(Err(Status::unauthenticated(
                    "credential did not match this channel instance",
                )))
                .await;
            return;
        }
    }

    let gate = gate::SeqGate::default();
    // #171: spawned inbound handlers not yet admitted; a clean half-close waits for them.
    let inflight = inflight::Inflight::default();
    // #155: at most this many `Ack` store calls in flight per session; a flooding session waits (nothing is dropped).
    let ack_permits = Arc::new(tokio::sync::Semaphore::new(MAX_ACKS_IN_FLIGHT));
    // W2 (review follow-up): a rotated/deleted channel instance's live
    // session must not keep processing frames on the old credential
    // forever -- `registry::revoke` cancels `cancel` after such a write
    // commits, and this select is what turns that into the read loop
    // actually stopping (and, via `tx` being dropped when this function
    // returns, the outbound stream ending too) rather than just outbound
    // routing going quiet while inbound frames keep being handled.
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::info!(
                    instance_id = %instance_id,
                    "ending a live channel session: its credential was rotated or the \
                     instance was deleted; the adapter must reconnect and re-verify"
                );
                // A revoke must not look like a clean disconnect on the
                // wire, for the same reason a credential mismatch doesn't
                // (see the comment on that path above): an explicit error
                // is what tells a reconnect loop "come back now, with a
                // fresh credential" rather than "the network blipped,
                // retry at the usual backoff".
                //
                // `Unauthenticated`, not `Aborted` (review follow-up):
                // `reference/channel-http`'s own `backoff_step` only
                // fast-paths `Code::Unauthenticated` (capped at
                // `MAX_AUTH_BACKOFF`, 2s) -- `Aborted` falls through to the
                // generic ceiling (up to 30s), which is wrong for this
                // case. This ends the session for the same reason a
                // rejected credential does (the adapter just needs to
                // re-read its Secret and reconnect), so it must get the
                // same fast backoff, not wait out a long-outage ceiling.
                // Best-effort: if the channel's full or the peer's already
                // gone, the stream still ends cleanly once `tx` drops
                // below.
                let _ = tx.try_send(Err(Status::unauthenticated("credential revoked")));
                break;
            }
            msg = inbound.next() => {
                match msg {
                    Some(Ok(msg)) => {
                        match msg.payload {
                            Some(ChannelPayload::Inbound(inbound_msg)) => {
                            // Each Inbound still runs in its own task (verification runs in
                            // parallel, and this loop never blocks on a turn), but its ordering
                            // slot is reserved HERE, in arrival order, so everything with a wire
                            // or registry effect happens in arrival order.
                            let slot = gate.reserve();
                            tokio::spawn(handle_inbound(
                                deps.clone(),
                                sink.clone(),
                                Origin {
                                    instance_id: instance_id.clone(),
                                    verified_hash: verified_hash.clone(),
                                    secret_chat: secret_chat.clone(),
                                    self_erase: self_erase.clone(),
                                    session_id,
                                    admitted: inflight.register(),
                                },
                                inbound_msg,
                                slot,
                            ));
                            }
                            // G7: applied INLINE (not spawned) so an event is in force before any later Inbound's task is spawned.
                            Some(ChannelPayload::IdentityEvent(ev)) => {
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    device::handle_identity_event(&deps.pool, &instance_id, ev),
                                )
                                .await;
                            }
                            // Roster report (spec 10, E16): reserve-then-spawn like a retraction, so the report is ordered behind every
                            // earlier Inbound's admission AND its conversation row (a first report may follow a group's first
                            // message), and successive reports apply in arrival order. The read loop never blocks on it, and
                            // the frame is not registered with `inflight`: it never sends on the session. Unbounded like
                            // retractions (the slot chain serialises them). The not-declared check is a registry read, no DB call.
                            Some(ChannelPayload::ConversationRoster(r)) => {
                                let declared =
                                    registry.session_declared_roster(&instance_id, session_id);
                                let slot = gate.reserve();
                                tokio::spawn(handle_roster(
                                    deps.clone(),
                                    instance_id.clone(),
                                    declared,
                                    r,
                                    slot,
                                ));
                            }
                            // Conversation context (spec 11): reserve-then-spawn like an Inbound. The slot keeps the frame behind every
                            // earlier Inbound's ADMISSION (it never overtakes the message it retracts at admission); whether that
                            // message is already STORED is exactly what `pending_retraction` closes. The read loop never blocks, and
                            // the frame is not registered with `inflight`: it never sends on the session.
                            Some(ChannelPayload::MessageRetracted(r)) => {
                                let slot = gate.reserve();
                                tokio::spawn(handle_retraction(
                                    deps.clone(),
                                    instance_id.clone(),
                                    r,
                                    slot,
                                ));
                            }
                            // #155: an `Ack` is honoured only from a session that declared `acks`;
                            // from any other it is read and discarded with no database call. The
                            // store call is spawned: this loop never blocks on the database.
                            Some(ChannelPayload::Ack(ack)) => {
                                if registry.session_declared_acks(&instance_id, session_id) {
                                    let permit = tokio::select! {
                                        p = ack_permits.clone().acquire_owned() => p.ok(),
                                        _ = cancel.cancelled() => None,
                                    };
                                    let Some(permit) = permit else { continue };
                                    let pool = deps.pool.clone();
                                    let registry = registry.clone();
                                    let instance_id = instance_id.clone();
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        if let Err(e) =
                                            outbox::handle_ack(&pool, &registry, &instance_id, ack, registry.presence().is_some())
                                                .await
                                        {
                                            tracing::warn!(error = %e, instance_id = %instance_id, "recording a channel ack failed");
                                        }
                                    });
                                }
                            }
                            // Adapter-sent Error: read and discarded.
                            _ => {}
                        }
                    }
                    // A failed inbound frame is told to the adapter (a clean close would look like a dropped
                    // connection), but only as a fixed, mapped status: never tonic/h2 error text.
                    Some(Err(status)) => {
                        tracing::warn!(instance_id = %instance_id, code = ?status.code(), error = %status.message(), "channel stream error; ending the session");
                        if let Some(forward) = forwardable_stream_error(&status) {
                            let _ = tx.try_send(Err(forward));
                        }
                        break;
                    }
                    // Clean EOF from the peer. #171: a frame read just before the half-close still gets its Start
                    // or refusal End on this (still live) session, so wait for the handlers to be admitted, bounded.
                    // A revoke ends the wait at once; on timeout the handlers carry on and route normally.
                    None => {
                        let wait = deps.turn_control.inbound_drain_timeout();
                        tokio::select! {
                            admitted = inflight.wait_admitted(wait) => {
                                if !admitted {
                                    tracing::warn!(instance_id = %instance_id, "detaching a half-closed session: in-flight inbounds were not admitted in time");
                                }
                            }
                            _ = cancel.cancelled() => {}
                        }
                        break;
                    }
                }
            }
        }
    }
    // `_session_guard` disconnects this session on drop (token-aware: it
    // only clears the sender if this session is still the attached one).
}

/// The session an `Inbound` arrived on: its channel instance and the credential hash that session
/// verified with (re-checked at dequeue, so a queued message dies with a revoked credential).
struct Origin {
    instance_id: String,
    verified_hash: String,
    secret_chat: Option<Arc<crate::secrets::chat::SecretChat>>,
    self_erase: Option<Arc<crate::self_erase::SelfErase>>,
    /// The registry session this Inbound arrived on; its turn's replies are pinned to it (S6, #54).
    session_id: registry::SessionId,
    /// #171: released once this Inbound's Start or refusal End has been sent (or on drop).
    admitted: inflight::Admitted,
}

/// What `verify_inbound` proved about an `Inbound`.
struct Verified {
    principal: kubeclaw_store::PrincipalId,
    signed_webhook: Option<crate::auth::signed_webhook::VerifiedSignedWebhook>,
    /// `Some(native)` only when the scheme is weak and the principal resolved to a linked, non-flagged user.
    weak_sender: Option<String>,
    /// The scheme is `none` or `adapter_attested`: link-code interception applies (spec section 8).
    weak: bool,
}

/// Architecture §7 steps 2-3, unchanged: resolves the principal for `verification`'s
/// scheme or refuses. Every `Err` is a fixed, wire-safe text (the detail went to the log
/// at the failure site, exactly as before this was split out of `handle_inbound_body`).
async fn verify_inbound(
    deps: &TurnDeps,
    instance_id: &str,
    verification: kubeclaw_store::Verification,
    inbound: &Inbound,
) -> Result<Verified, VerifyError> {
    let mut signed_webhook: Option<crate::auth::signed_webhook::VerifiedSignedWebhook> = None;
    let mut weak_sender: Option<String> = None;
    let weak = matches!(
        verification,
        kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested
    );
    let principal = match verification {
        // G7: adapter_attested resolves identity exactly like none (an exact identity row, else anonymous); the cap differs, not the lookup.
        kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested => {
            if !inbound.signed_payload.is_empty() {
                // Never guess a scheme (M2d spec §4): a payload presented on
                // a `none` channel is rejected outright rather than run
                // through OIDC verification on spec.
                tracing::error!(
                    instance_id = %instance_id,
                    "rejecting turn: a signed_payload was presented on a channel with no \
                     verification scheme"
                );
                return Err(VerifyError::Invalid(
                    "this channel does not accept signed payloads",
                ));
            }
            // G7: the fingerprint is adapter-asserted free text. Refuse (never truncate) before it can reach SQL.
            if !kubeclaw_store::identity::fingerprint_is_valid(&inbound.attested_fingerprint) {
                return Err(VerifyError::Invalid("the attested fingerprint is invalid"));
            }
            let provider = format!("channel:{instance_id}");
            match kubeclaw_store::resolve_principal(&deps.pool, &provider, &inbound.native_identity)
                .await
            {
                Ok(Some(p)) => match device::check_fingerprint(
                    &deps.pool,
                    instance_id,
                    &provider,
                    &inbound.native_identity,
                    &inbound.attested_fingerprint,
                    p,
                )
                .await
                {
                    Ok(true) => {
                        weak_sender = Some(inbound.native_identity.clone());
                        p
                    }
                    // The identity is (or just became) needs_relink: this message is anonymous.
                    Ok(false) => kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
                    Err(e) => {
                        tracing::error!(error = %e, instance_id = %instance_id, "fingerprint check failed");
                        return Err(VerifyError::Unavailable);
                    }
                },
                // Architecture §4.2 and §7 step 3: an unresolved identity is
                // not a rejection, it is the built-in anonymous principal --
                // "a conversation and zero tools". `ANONYMOUS_PRINCIPAL` is
                // a real seeded `user` row with zero grants (migration
                // 0010_anonymous_principal.sql), so the turn proceeds
                // exactly like any other principal's; RBAC's
                // grants∩ceiling intersection alone is what leaves it with
                // no visible tools, with no special case here.
                Ok(None) => kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
                Err(e) => {
                    // Task 10 fix: log the real error (may contain
                    // query/schema fragments) but never put it on the wire
                    // to a party outside the coordinator -- send a generic,
                    // stable message instead.
                    tracing::error!(error = %e, instance_id = %instance_id, "looking up identity failed");
                    return Err(VerifyError::Unavailable);
                }
            }
        }
        kubeclaw_store::Verification::OidcJwt => {
            match verify_and_resolve_oidc_principal(deps, instance_id, &inbound.signed_payload)
                .await
            {
                Ok(p) => p,
                Err((kind, e)) => {
                    // A failed verification never downgrades to anonymous --
                    // that would make this weaker than the placeholder guard
                    // it replaced. `e` describes *why* verification failed
                    // (bad signature, expired, wrong issuer/audience, no
                    // verifier configured, absent signed_payload, ...) --
                    // never the token itself, which must never be logged.
                    tracing::error!(
                        error = %e,
                        instance_id = %instance_id,
                        "rejecting turn: identity verification failed"
                    );
                    return Err(kind);
                }
            }
        }
        kubeclaw_store::Verification::MatrixEvent => {
            // M2d task 4 (spec §4/M5/M6/M14): the coordinator fetches the
            // claimed event from the homeserver ITSELF, through the broker,
            // with its own minted token (`deps.matrix`) -- it never trusts
            // what the adapter claimed on the wire. Three distinct failure
            // modes share the same generic wire message
            // ("this channel requires verified identity, which is not
            // available") as the `OidcJwt` arm's equivalent failures: an
            // absent/malformed signed_payload and "no verifier configured"
            // are both "verification could not even be attempted", not
            // "verification ran and failed". Only an actual
            // `MatrixVerifier::verify` failure -- the event genuinely didn't
            // match, or couldn't be fetched -- gets its own message, so an
            // operator reading logs can tell "misconfigured" apart from
            // "a forged/stale event was rejected".
            if inbound.signed_payload.is_empty() {
                tracing::error!(
                    instance_id = %instance_id,
                    "rejecting turn: no matrix event_id (signed_payload) was presented"
                );
                return Err(VerifyError::Invalid(IDENTITY_INVALID_MESSAGE));
            }
            let event_id = match std::str::from_utf8(&inbound.signed_payload) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        instance_id = %instance_id,
                        "rejecting turn: matrix signed_payload is not valid UTF-8"
                    );
                    return Err(VerifyError::Invalid(IDENTITY_INVALID_MESSAGE));
                }
            };
            let Some(verifier) = deps.matrix.as_deref() else {
                tracing::error!(
                    instance_id = %instance_id,
                    "rejecting turn: no Matrix verifier is configured for this coordinator"
                );
                return Err(VerifyError::Unavailable);
            };

            let claim = crate::auth::matrix::MatrixClaim {
                room_id: &inbound.conversation_ref,
                sender: &inbound.native_identity,
                body: &inbound.text,
            };
            if let Err(e) = verifier.verify(&claim, event_id).await {
                // Detail to the log (never the event body, which never
                // appears in this error in the first place -- see
                // `MatrixVerifier::verify`), a generic message on the wire.
                tracing::error!(
                    error = %e,
                    instance_id = %instance_id,
                    "rejecting turn: matrix event verification failed"
                );
                return Err(e.into());
            }

            // M14: the principal is the linked user or anonymous -- never
            // auto-provisioned. `resolve_principal` only ever reports what
            // the `identity` table already holds.
            let provider = format!("channel:{instance_id}");
            match kubeclaw_store::resolve_principal(&deps.pool, &provider, &inbound.native_identity)
                .await
            {
                Ok(Some(p)) => p,
                Ok(None) => kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
                Err(e) => {
                    tracing::error!(error = %e, instance_id = %instance_id, "looking up identity failed");
                    return Err(VerifyError::Unavailable);
                }
            }
        }
        // Risk 97 gap-closure (docs/specs/2026-10-01-v2-signed-webhook.md):
        // the coordinator verifies the HMAC-SHA256 signature over the raw
        // request ITSELF, through the broker (`auth::signed_webhook::
        // verify_signed_webhook`), never trusting the adapter's own
        // `Inbound.text`/`native_identity`/`conversation_ref` claims
        // directly -- exactly the same "verify against ground truth"
        // discipline `MatrixEvent`'s arm above follows. Every failure
        // variant (`SignedWebhookReject`) maps to the SAME generic wire
        // message every other scheme's verification failure uses here --
        // only the fixed `reason()` string is logged server-side, never
        // put on the wire, so a captured/forged delivery (or a
        // misconfigured instance, R-SW7) cannot learn why it was refused.
        kubeclaw_store::Verification::SignedWebhook => {
            match crate::auth::signed_webhook::verify_signed_webhook(deps, instance_id, inbound)
                .await
            {
                Ok(v) => {
                    let p = v.principal;
                    signed_webhook = Some(v);
                    p
                }
                Err(reject_reason) => {
                    tracing::error!(
                        reason = reject_reason.reason(),
                        instance_id = %instance_id,
                        "rejecting turn: signed_webhook verification failed"
                    );
                    return Err((&reject_reason).into());
                }
            }
        }
    };

    Ok(Verified {
        principal,
        signed_webhook,
        weak_sender,
        weak,
    })
}

/// The outcome of the parallel PREPARE phase (spec §4.2 steps 1-6): data only, no
/// registry or wire effect yet.
enum Admit {
    Refuse {
        code: &'static str,
        message: String,
    },
    Cancel {
        owner: Owner,
        idem: Option<String>,
    },
    /// A link-code attempt (code or YES): handled sequenced, never a turn, never in the transcript.
    LinkCode(crate::identity_link::LinkAttempt),
    /// `/approve` or `/deny` (spec 3.5): decided against the pending-approval registry, never a turn, never in history.
    Approval {
        command: crate::turn::approval::Command,
        owner: Owner,
        idem: Option<String>,
    },
    /// A structured APPROVE or DENY control (docs/specs/2026-11-20-v2-structured-approvals.md, 4.4): decided like `/approve`,
    /// never a turn, never in history.
    ApprovalControl {
        approval_id: String,
        arguments_sha256: String,
        decision: crate::turn::approval::Decision,
        owner: Owner,
        idem: Option<String>,
    },
    /// A `/secret` command (spec 5.2): consumed here, never a turn, never in the transcript, never logged.
    Secret(crate::secrets::chat::SecretAttempt),
    /// `/forget-me` (data governance 8.1): consumed here like a link code, never a turn, never in history, never logged.
    SelfEraseRequest(crate::self_erase::SelfEraseAttempt),
    /// `ERASE ME` while an unexpired pending row exists for this conversation.
    SelfEraseConfirm(crate::self_erase::SelfEraseAttempt),
    /// `/notices` (capability notices 4.2): consumed here like `/forget-me`, never a turn, never in history, never logged.
    Notices(crate::capability_notice::NoticesAttempt),
    Message(Accepted),
}

struct Accepted {
    owner: Owner,
    principal: kubeclaw_store::PrincipalId,
    /// The verified dedupe key; `None` = nothing to gate on.
    idem: Option<String>,
    text: String,
    attachments: Vec<AttachmentRef>,
    /// See `Verified::weak_sender`; re-checked at dequeue.
    weak_sender: Option<String>,
    /// Spec 5.1: the admitting Inbound's conversation was DIRECT as the adapter declared it. Becomes `TurnContext::origin`.
    direct: bool,
    /// The Inbound's `native_identity` verbatim; becomes `TurnContext::native_identity` (what `History` reports).
    native_identity: String,
    /// The Inbound's raw `conversation_kind` (the proto value); `record_kind` writes it in `run_accepted`.
    conversation_kind: i32,
    /// The Inbound's `native_message_id` verbatim; becomes `TurnContext::native_message_id` when storable.
    native_message_id: String,
    /// D7: may create a NEW conversation owned by `principal` (`may_claim`).
    claim: bool,
}

impl Accepted {
    /// The durable form (docs/specs/2026-11-30-v2-durable-turns.md T3): every data field plus the admitting credential's hash.
    fn to_payload(&self, verified_hash: &str) -> crate::turn::durable::InboundTurnPayload {
        let (owner_principal, owner_anon_subject) = self.owner.parts();
        crate::turn::durable::InboundTurnPayload {
            owner_principal: owner_principal.0,
            owner_anon_subject: owner_anon_subject.map(str::to_string),
            principal: self.principal.0,
            idem: self.idem.clone(),
            text: self.text.clone(),
            attachments: self.attachments.iter().map(Into::into).collect(),
            weak_sender: self.weak_sender.clone(),
            direct: self.direct,
            // Only what `run_accepted` would store survives (`storable_*`): a NUL or an over-long id means "absent" either way.
            native_identity: storable_native_identity(self.native_identity.clone()).unwrap_or_default(),
            conversation_kind: self.conversation_kind,
            native_message_id: storable_native_message_id(self.native_message_id.clone()).unwrap_or_default(),
            claim: self.claim,
            verified_hash: verified_hash.to_string(),
        }
    }

    /// The inverse of [`Self::to_payload`] (used by recovery); the second value is the stored `verified_hash`.
    fn from_payload(p: crate::turn::durable::InboundTurnPayload) -> (Accepted, String) {
        let owner = p.owner();
        let accepted = Accepted {
            owner,
            principal: kubeclaw_store::PrincipalId(p.principal),
            idem: p.idem,
            text: p.text,
            attachments: p.attachments.into_iter().map(Into::into).collect(),
            weak_sender: p.weak_sender,
            direct: p.direct,
            native_identity: p.native_identity,
            conversation_kind: p.conversation_kind,
            native_message_id: p.native_message_id,
            claim: p.claim,
        };
        (accepted, p.verified_hash)
    }
}

impl Admit {
    fn refuse(code: &'static str, message: &str) -> Admit {
        Admit::Refuse {
            code,
            message: message.to_string(),
        }
    }
}

/// What `History` may report as a sender: `Inbound.native_identity` is adapter-supplied and otherwise unbounded, so only a value that
/// passes the one native-identity rule (non-empty, <= 256 chars, no control character) is stored; anything else is stored as absent.
fn storable_native_identity(native: String) -> Option<String> {
    device::valid_native(&native).then_some(native)
}

/// What a retraction can later find by: `Inbound.native_message_id` is adapter-supplied and unbounded, and it becomes a btree key
/// (`message_native_message_idx`, the `pending_retraction` primary key), so only a value that passes the one store rule
/// (non-empty, at most 256 BYTES, no NUL) is stored; anything else is stored as absent and the message still runs.
fn storable_native_message_id(native: String) -> Option<String> {
    kubeclaw_store::conversation::valid_native_message_id(&native).then_some(native)
}

/// The turn origin an admitted Inbound produces: DIRECT only when the adapter declared the conversation DIRECT (spec 5.1; the same
/// fail-closed rule `device::conversation_is_direct` applies for `dm_only`).
pub(crate) fn origin_for_conversation_kind(raw_kind: i32) -> crate::secrets::resolve::TurnOrigin {
    crate::secrets::resolve::TurnOrigin {
        direct: device::conversation_is_direct(raw_kind),
    }
}

/// Spec section 10 and the group-policy spec: on an `adapter_attested` instance DIRECT always passes; GROUP passes only under
/// `GroupPolicy::Members`; UNSPECIFIED and any unknown number are refused under either policy (fail closed). Every other scheme is
/// skipped. Exhaustive on the scheme on purpose (a new scheme is a compile error here).
fn refuse_for_group_policy(
    verification: kubeclaw_store::Verification,
    policy: kubeclaw_store::GroupPolicy,
    raw_kind: i32,
) -> bool {
    match verification {
        kubeclaw_store::Verification::AdapterAttested => {
            !(device::conversation_is_direct(raw_kind)
                || (policy == kubeclaw_store::GroupPolicy::Members
                    && device::conversation_is_group(raw_kind)))
        }
        kubeclaw_store::Verification::None
        | kubeclaw_store::Verification::OidcJwt
        | kubeclaw_store::Verification::MatrixEvent
        | kubeclaw_store::Verification::SignedWebhook => false,
    }
}

/// Dequeue re-check of the group gate: the instance's policy or its channel type's verification may have changed while the message
/// queued. DIRECT is never refused (no query). Any read error refuses (fail closed).
async fn group_refused_now(pool: &sqlx::PgPool, instance_id: &str, raw_kind: i32) -> bool {
    if device::conversation_is_direct(raw_kind) {
        return false;
    }
    let verification = match kubeclaw_store::channel_verification(pool, instance_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(instance_id = %instance_id, error = %e, "dequeue group-policy re-check: reading the verification failed; ending the message (fail closed)");
            return true;
        }
    };
    if verification != kubeclaw_store::Verification::AdapterAttested {
        return false;
    }
    let policy = match kubeclaw_store::channel_group_policy(pool, instance_id).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(instance_id = %instance_id, error = %e, "dequeue group-policy re-check: reading the group policy failed; ending the message (fail closed)");
            return true;
        }
    };
    refuse_for_group_policy(verification, policy, raw_kind)
}

/// Turn resume's re-admission check (docs/specs/2026-12-01-v2-turn-resume.md 9.1): the identity-link check of the dequeue gate for the
/// recorded weak sender. `true` = refuse (a flagged row, or a failed lookup: fail closed).
pub(crate) async fn resume_owner_needs_relink(pool: &sqlx::PgPool, instance_id: &str, weak_sender: Option<&str>) -> bool {
    device::owner_needs_relink(pool, instance_id, weak_sender).await
}

/// Turn resume's re-admission check (spec 9.1): the dequeue gate's group-policy re-check for the recorded conversation kind. `true` =
/// refuse (a failed read too: fail closed).
pub(crate) async fn resume_group_refused(pool: &sqlx::PgPool, instance_id: &str, raw_kind: i32) -> bool {
    group_refused_now(pool, instance_id, raw_kind).await
}

/// May a CANCEL be honoured on a channel with this verification scheme? Only where a replayed CANCEL is harmless or `control`
/// is bound to what the scheme authenticates (spec D8, S3). Exhaustive on purpose: a new scheme is a compile error here.
/// An oidc CANCEL runs the full verifier, so a valid token from a never-seen subject provisions the same zero-grant user a message would.
fn cancel_covered(verification: kubeclaw_store::Verification) -> bool {
    match verification {
        // No signed message exists to capture and replay; the adapter is already the authority for identity and text.
        kubeclaw_store::Verification::None
        | kubeclaw_store::Verification::AdapterAttested
        // oidc_jwt (S3, D23-D25): the ID token proves identity only and is presented fresh on every Inbound, so a captured
        // token can already send arbitrary messages; a replayed CANCEL can only cancel that principal's OWN turn. An oidc
        // CANCEL therefore runs the full verifier (expired/invalid/disabled refuse like a message).
        | kubeclaw_store::Verification::OidcJwt => true,
        // matrix_event / signed_webhook: `control` is bound by neither scheme's artefact; refused before any verifier call.
        kubeclaw_store::Verification::MatrixEvent | kubeclaw_store::Verification::SignedWebhook => false,
    }
}

/// May an APPROVE or DENY control be honoured on a channel with this verification scheme? Exactly where CANCEL is: both are
/// `Inbound.control` values, and a replayed one is only acceptable where `control` is bound to what the scheme authenticates
/// (spec 6, "Signed control"). Delegating keeps the two tables from drifting; `cancel_covered` stays exhaustive.
fn approval_control_covered(verification: kubeclaw_store::Verification) -> bool {
    cancel_covered(verification)
}

/// P1 hygiene: once a `/secret` command has been parsed into its `Zeroizing` value, wipe the plain copies the Inbound still owns:
/// `text`, the signed_webhook `signed_request.body` (it carries the same text) and `signed_payload`. This is best effort and says
/// nothing more than that: the prost-decoded wire buffer and the gRPC/HTTP2 transport buffers below this layer, and any allocator
/// copies from `String` growth, are out of reach. The VERIFIED signed_webhook text clone is wiped in `prepare` right after parsing.
fn scrub_secret_inbound(inbound: &mut Inbound) {
    use zeroize::Zeroize;
    inbound.text.zeroize();
    inbound.signed_payload.zeroize();
    if let Some(r) = inbound.signed_request.as_mut() {
        r.body.zeroize();
    }
}

/// A consumed `/secret` command leaves no plain copy on the live Inbound.
fn scrub_if_secret(admit: &Admit, inbound: &mut Inbound) {
    if matches!(admit, Admit::Secret(_)) {
        scrub_secret_inbound(inbound);
    }
}

/// How one reply ends.
enum Reply<'a> {
    Error { code: &'a str, message: &'a str },
    Ack(&'a str),
}

/// `record_seen` on the message's own key, answered here when the message is not to proceed: a duplicate gets `duplicate_delivery`, a
/// failed record `identity_unavailable`. True when the caller goes on to handle the command.
async fn seen_or_reply(
    deps: &TurnDeps,
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    bound: &AtomicBool,
    idem: &Option<String>,
) -> bool {
    match record_seen(deps, instance_id, idem).await {
        Seen::Proceed => true,
        Seen::Duplicate => {
            respond_duplicate(sink, instance_id, turn_id, conversation_ref, bound).await;
            false
        }
        Seen::Failed => {
            let wire = Reply::Error { code: IDENTITY_UNAVAILABLE_CODE, message: IDENTITY_UNAVAILABLE_MESSAGE };
            respond(sink, instance_id, turn_id, conversation_ref, bound, wire).await;
            false
        }
    }
}

/// The `/notices` arm: `seen_or_reply` first, then one `Ack` or `Error` reply.
async fn notices_reply(
    deps: &TurnDeps,
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    bound: &AtomicBool,
    attempt: &crate::capability_notice::NoticesAttempt,
) {
    use crate::capability_notice::{NoticesReply, NOTICE_REFUSED_CODE};
    if !seen_or_reply(deps, sink, instance_id, turn_id, conversation_ref, bound, attempt.idem()).await {
        return;
    }
    let reply = crate::capability_notice::handle(deps, instance_id, conversation_ref, attempt).await;
    let wire = match &reply {
        NoticesReply::Ack(t) => Reply::Ack(t),
        NoticesReply::Refused(t) => Reply::Error { code: NOTICE_REFUSED_CODE, message: t },
        NoticesReply::Unavailable => Reply::Error { code: IDENTITY_UNAVAILABLE_CODE, message: IDENTITY_UNAVAILABLE_MESSAGE },
    };
    respond(sink, instance_id, turn_id, conversation_ref, bound, wire).await;
}

/// Binds `turn_id` to the instance and emits its `OutboundStart`. Called inside
/// the sequenced section, so the Start of every accepted/refused `Inbound` is emitted in
/// arrival order. `bound` tells `handle_inbound`'s panic handler the turn is now the
/// sink's concern.
async fn accept(
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    bound: &AtomicBool,
) {
    sink.bind_turn(turn_id, instance_id);
    bound.store(true, Ordering::SeqCst);
    if let Err(e) = sink.send_start(turn_id, conversation_ref).await {
        tracing::error!(error = %e, turn_id = %turn_id, "delivering an OutboundStart failed");
    }
}

/// Sends the one End of a refused/failed turn; a delivery failure is logged, never propagated.
async fn end_coded(sink: &RegistryOutboundSink, turn_id: &str, code: &str, message: &str) {
    log_end_failure(turn_id, sink.send_end_coded(turn_id, code, message).await);
}

/// Sends the success ack End of a CANCEL (plain text, no error).
async fn end_ack(sink: &RegistryOutboundSink, turn_id: &str, text: &str) {
    log_end_failure(
        turn_id,
        sink.send_end(turn_id, text, None, OutboundRich::default())
            .await,
    );
}

fn log_end_failure<T>(turn_id: &str, result: anyhow::Result<T>) {
    if let Err(e) = result {
        tracing::error!(error = %e, turn_id = %turn_id, "delivering an OutboundEnd failed");
    }
}

/// A complete reply for an `Inbound` that never becomes a turn: Start, then End.
async fn respond(
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    bound: &AtomicBool,
    reply: Reply<'_>,
) {
    accept(sink, instance_id, turn_id, conversation_ref, bound).await;
    match reply {
        Reply::Error { code, message } => end_coded(sink, turn_id, code, message).await,
        Reply::Ack(text) => end_ack(sink, turn_id, text).await,
    }
}

/// The explicit answer to a replayed delivery the coordinator drops: a Start carrying the replay's own
/// `idempotency_key` (origin REPLY), then an End with `duplicate_delivery`. `OutboundEnd` has no key field, so the
/// Start is what lets the adapter tie the End to the message it re-sent. The turn is never run.
async fn respond_duplicate(
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    bound: &AtomicBool,
) {
    respond(
        sink,
        instance_id,
        turn_id,
        conversation_ref,
        bound,
        Reply::Error {
            code: DUPLICATE_DELIVERY_CODE,
            message: DUPLICATE_DELIVERY_MESSAGE,
        },
    )
    .await;
}

/// The owner an approval decision is matched against: the same one the turn gate registers with (`TurnContext::native_identity` is
/// the storable form, absent = "").
fn approval_owner(verified: &Verified, inbound: &Inbound) -> Owner {
    Owner::new(
        verified.principal,
        storable_native_identity(inbound.native_identity.clone()).as_deref().unwrap_or(""),
    )
}

/// The shared admission of `/approve` text and APPROVE/DENY controls: a replayed key gets `duplicate_delivery`, a dedupe-store
/// failure `identity_unavailable`, and otherwise `decide` produces the reply.
///
/// The dedupe record, written once, before `decide` (which awaits the row) is polled.
///
/// The idempotency record is written BEFORE the registry or parked work runs. A transient database error on the parked path therefore
/// burns the key: an adapter retry of the same delivery is answered `duplicate_delivery` and the user has to retype the command.
async fn approval_reply_async(
    deps: &TurnDeps,
    instance_id: &str,
    idem: &Option<String>,
    decide: impl std::future::Future<Output = Reply<'static>>,
) -> Reply<'static> {
    match record_seen(deps, instance_id, idem).await {
        Seen::Duplicate => Reply::Error {
            code: DUPLICATE_DELIVERY_CODE,
            message: DUPLICATE_DELIVERY_MESSAGE,
        },
        Seen::Failed => Reply::Error {
            code: IDENTITY_UNAVAILABLE_CODE,
            message: IDENTITY_UNAVAILABLE_MESSAGE,
        },
        Seen::Proceed => decide.await,
    }
}

/// Success is `Approved.` / `Denied.`; every failure is the one `no_pending_approval` reply, so a mismatch is never an oracle.
fn decision_reply(decided: bool, decision: crate::turn::approval::Decision) -> Reply<'static> {
    use crate::turn::approval::Decision;
    match (decided, decision) {
        (true, Decision::Approve) => Reply::Ack(APPROVED_ACK),
        (true, Decision::Deny) => Reply::Ack(DENIED_ACK),
        (false, _) => Reply::Error {
            code: NO_PENDING_APPROVAL_CODE,
            message: NO_PENDING_APPROVAL_MESSAGE,
        },
    }
}

/// Spec R6 step: records the dedupe key as seen. `Proceed` also when there is no key.
enum Seen {
    Proceed,
    Duplicate,
    Failed,
}

async fn record_seen(deps: &TurnDeps, instance_id: &str, idem: &Option<String>) -> Seen {
    let Some(key) = idem else {
        return Seen::Proceed;
    };
    match kubeclaw_store::inbound::mark_inbound_seen(&deps.pool, instance_id, key).await {
        Ok(true) => Seen::Proceed,
        Ok(false) => {
            tracing::debug!(
                instance_id = %instance_id,
                dedupe_key = ?key,
                "dropping duplicate inbound delivery"
            );
            Seen::Duplicate
        }
        Err(e) => {
            // Fail closed: an inbound we cannot prove is new must not start a turn.
            tracing::error!(error = %e, instance_id = %instance_id, "inbound dedupe check failed");
            Seen::Failed
        }
    }
}

/// T3: [`record_seen`] for a message that carries a turn. In ONE transaction it records the dedupe key and inserts the `turn` row
/// (payload = the message's data plus the admitting credential), `running` on the immediate path and `queued` on the queued one.
/// Same outcomes as `record_seen`. A message with no key inserts its row unconditionally. If the row insert fails (with or without a
/// key: the store runs it in a savepoint, so the recorded key stands) the turn still runs (it only loses its durability), exactly as
/// it ran with no database write at all before; a failure of the dedupe step itself fails closed.
async fn admit_turn(
    deps: &TurnDeps,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    m: &Accepted,
    verified_hash: &str,
    running: bool,
) -> Seen {
    let Some(id) = crate::turn::durable::turn_uuid(turn_id) else {
        return record_seen(deps, instance_id, &m.idem).await;
    };
    let row = crate::turn::durable::inbound_row(
        deps.background.instance_id(),
        id,
        instance_id,
        conversation_ref,
        m.principal.0,
        &m.to_payload(verified_hash),
    );
    let admitted = async {
        let mut tx = deps.pool.begin().await?;
        let outcome = kubeclaw_store::turn::admit_inbound_turn(&mut tx, instance_id, m.idem.as_deref(), &row, running).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(outcome)
    }
    .await;
    match admitted {
        Ok(kubeclaw_store::turn::AdmitOutcome::Recorded) => Seen::Proceed,
        // The key is recorded (same transaction) but the row insert failed alone: the turn runs without a durable record, like the
        // keyless case below. Distinct from a dedupe failure, which fails closed.
        Ok(kubeclaw_store::turn::AdmitOutcome::KeyOnly(why)) => {
            tracing::warn!(error = %why, instance_id = %instance_id, "turn row insert failed; running without a durable record");
            Seen::Proceed
        }
        Ok(kubeclaw_store::turn::AdmitOutcome::Duplicate) => {
            tracing::debug!(instance_id = %instance_id, dedupe_key = ?m.idem, "dropping duplicate inbound delivery");
            Seen::Duplicate
        }
        Err(e) if m.idem.is_none() => {
            tracing::warn!(error = %e, instance_id = %instance_id, "turn row insert failed; running without a durable record");
            Seen::Proceed
        }
        Err(e) => {
            // The dedupe step itself (or the transaction) failed. Fail closed: an inbound we cannot prove is new must not start a turn.
            tracing::error!(error = %e, instance_id = %instance_id, "inbound dedupe check failed");
            Seen::Failed
        }
    }
}

/// A `MessageRetracted` frame: wait for the session's ordering turn, tombstone (or park) the message, release the slot. Emits
/// nothing on the wire, creates no turn and no dedupe row. A store error is logged and dropped (the adapter may resend); the
/// frame's content is an id, never message text, but the ref and id are still kept out of the log line (adapter-controlled).
/// The slot is held through the store call (Ruling 9): the unwind of a panic drops it like any other.
async fn handle_retraction(deps: Arc<TurnDeps>, instance_id: String, r: MessageRetracted, slot: gate::SeqSlot) {
    slot.wait_turn().await;
    match kubeclaw_store::conversation::retract_message(&deps.pool, &instance_id, &r.conversation_ref, &r.native_message_id).await {
        Ok(outcome) => tracing::debug!(instance_id = %instance_id, outcome = ?outcome, "message retraction handled"),
        Err(e) => tracing::warn!(instance_id = %instance_id, error = %e, "handling a message retraction failed; the adapter may resend it"),
    }
    drop(slot);
}

/// A `ConversationRoster` frame (E16): wait for the session's ordering turn, then for every earlier admitted Inbound to have
/// ensured its conversation row (an Inbound releases its slot at admission, just BEFORE `run_accepted` creates the row), then
/// apply the report. The 10 s bound covers the wait and the apply; a timeout or error is logged and never ends the session.
/// The slot is held throughout, so later frames queue behind the report.
async fn handle_roster(
    deps: Arc<TurnDeps>,
    instance_id: String,
    declared: bool,
    r: kubeclaw_proto::channel::ConversationRoster,
    slot: gate::SeqSlot,
) {
    slot.wait_turn().await;
    let applied = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        slot.wait_ensured().await;
        crate::activity::roster::handle_report(&deps.pool, deps.turn_control.activity(), &instance_id, declared, r).await
    })
    .await;
    match applied {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, instance_id = %instance_id, "applying a conversation roster report failed"),
        Err(_) => tracing::warn!(instance_id = %instance_id, "applying a conversation roster report timed out"),
    }
    drop(slot);
}

/// Task 10 fix (kept): wrapped in `catch_unwind`. If a panic happens after `accept` but
/// before `run_turn` sends its `OutboundEnd`, the adapter would otherwise wait forever
/// after its `OutboundStart`; `bound` says whether the turn is the sink's concern and, if
/// so, this releases the adapter with a terminal error itself. The `SeqSlot` and the
/// `SlotGuard` are dropped by the unwind.
async fn handle_inbound(
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    origin: Origin,
    inbound: Inbound,
    slot: gate::SeqSlot,
) {
    let instance_id = origin.instance_id.clone();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let bound = Arc::new(AtomicBool::new(false));
    // Every Start this Inbound's turn emits echoes the Inbound's own key and native id (set before `prepare`, which
    // may scrub the Inbound), so the adapter can bind a reply by key instead of by arrival order.
    sink.set_start_meta(
        &turn_id,
        sink::StartMeta::reply(&inbound.idempotency_key, &inbound.native_message_id),
    );
    sink.pin_turn(&turn_id, origin.session_id);

    let deps_for_panic = deps.clone();
    let result = AssertUnwindSafe(handle_inbound_body(
        deps,
        sink.clone(),
        origin,
        inbound,
        turn_id.clone(),
        bound.clone(),
        slot,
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
        // A panic between admission and the turn leaves its row unfinished (this process keeps renewing its lease): end it.
        crate::turn::durable::end_row(&deps_for_panic, &turn_id, kubeclaw_store::turn::EndReason::Failed).await;
        if bound.load(Ordering::SeqCst) {
            // Generic on the wire, detail in the log above (a panic payload is arbitrary
            // internal text). A second End for a turn that already ended is unroutable.
            let _ = sink
                .send_end(
                    &turn_id,
                    "",
                    Some("internal error".to_string()),
                    OutboundRich::default(),
                )
                .await;
        }
    }
    sink.forget_turn(&turn_id);
}

async fn handle_inbound_body(
    deps: Arc<TurnDeps>,
    sink: Arc<RegistryOutboundSink>,
    origin: Origin,
    mut inbound: Inbound,
    turn_id: String,
    bound: Arc<AtomicBool>,
    slot: gate::SeqSlot,
) {
    let Origin {
        instance_id,
        verified_hash,
        secret_chat,
        self_erase,
        session_id: _,
        admitted,
    } = origin;
    // PREPARE (parallel): no registry or wire effect.
    // Bounded: this runs while this message holds its session ordering slot, so a stuck
    // verifier or database call must not block every later message of the session forever.
    let admit = match tokio::time::timeout(
        deps.turn_control.prepare_timeout(),
        inbound_prep::prepare_admit(&deps, &instance_id, &verified_hash, &mut inbound),
    )
    .await
    {
        Ok(admit) => admit,
        Err(_) => {
            tracing::error!(
                instance_id = %instance_id,
                turn_id = %turn_id,
                timeout_secs = deps.turn_control.prepare_timeout().as_secs_f64(),
                "refusing an inbound: its verification/setup did not finish in time"
            );
            Admit::refuse(SETUP_FAILED_CODE, SETUP_TIMED_OUT_MESSAGE)
        }
    };
    let conversation_ref = inbound.conversation_ref;

    // SEQUENCED: every effect below happens in arrival order.
    slot.wait_turn().await;
    let m = match admit {
        Admit::Refuse { code, message } => {
            // Issue #71: a frame refused at admission never reaches `run_turn`, so its one lifecycle line is here.
            // A rejected control frame (cancel / approval control unsupported, unsupported control) is not a turn: no lifecycle line.
            if code != CANCEL_NOT_SUPPORTED_CODE
                && code != UNSUPPORTED_CONTROL_CODE
                && code != APPROVAL_CONTROL_NOT_SUPPORTED_CODE
            {
                tracing::info!(
                    turn_id = %turn_id, instance_id = %instance_id, outcome = "refused", refusal = code,
                    "turn finished"
                );
            }
            respond(
                &sink,
                &instance_id,
                &turn_id,
                &conversation_ref,
                &bound,
                Reply::Error {
                    code,
                    message: &message,
                },
            )
            .await;
            return;
        }
        Admit::Cancel { owner, idem } => {
            let key = SlotKey::new(&instance_id, &conversation_ref);
            let nothing = Reply::Error {
                code: NOTHING_TO_CANCEL_CODE,
                message: NOTHING_TO_CANCEL_MESSAGE,
            };
            // Exactly one reply to every CANCEL, on its own turn id. Silence is never
            // success; a stranger and "nothing running" get the identical error. The key (if
            // any) is recorded BEFORE the cancel is applied; a replay of an already-seen key is
            // answered `nothing_to_cancel` (this delivery cancelled nothing) and has no effect.
            let reply = match record_seen(&deps, &instance_id, &idem).await {
                Seen::Duplicate => nothing,
                Seen::Failed => Reply::Error {
                    code: IDENTITY_UNAVAILABLE_CODE,
                    message: IDENTITY_UNAVAILABLE_MESSAGE,
                },
                Seen::Proceed => {
                    // Same code path the admin cancel uses for a queued turn (spec D11): the
                    // owner's running turn is cancelled, the owner's queued messages removed.
                    let report = deps.turn_control.cancel_for_owner(
                        &key,
                        &owner,
                        Canceller::Principal(owner.principal()),
                    );
                    // The same cancel as row flags, for the owner's turns on every replica (running and queued): bounded, and the
                    // local cancel above stands whatever it does.
                    let flagged = admit::flag_owner_turns(&deps, &instance_id, &conversation_ref, &owner).await;
                    if report.any() || flagged > 0 {
                        Reply::Ack(CANCEL_ACK_TEXT)
                    } else {
                        nothing
                    }
                }
            };
            respond(
                &sink,
                &instance_id,
                &turn_id,
                &conversation_ref,
                &bound,
                reply,
            )
            .await;
            return;
        }
        Admit::Approval { command, owner, idem } => {
            let at = (instance_id.as_str(), conversation_ref.as_str());
            let reply = approval_cmd::command_reply(&deps, at, &idem, &owner, command).await;
            respond(&sink, &instance_id, &turn_id, &conversation_ref, &bound, reply).await;
            return;
        }
        Admit::ApprovalControl { approval_id, arguments_sha256, decision, owner, idem } => {
            let at = (instance_id.as_str(), conversation_ref.as_str());
            let control = (approval_id.as_str(), arguments_sha256.as_str(), decision);
            let reply = approval_cmd::control_reply(&deps, at, &idem, &owner, control).await;
            respond(&sink, &instance_id, &turn_id, &conversation_ref, &bound, reply).await;
            return;
        }
        Admit::LinkCode(attempt) => {
            // Sequenced, after record_seen on the message's own idempotency key (a duplicate delivery gets Start + End `duplicate_delivery`).
            match record_seen(&deps, &instance_id, &attempt.idem).await {
                Seen::Duplicate => {
                    respond_duplicate(&sink, &instance_id, &turn_id, &conversation_ref, &bound)
                        .await;
                    return;
                }
                Seen::Failed => {
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Error {
                            code: IDENTITY_UNAVAILABLE_CODE,
                            message: IDENTITY_UNAVAILABLE_MESSAGE,
                        },
                    )
                    .await;
                    return;
                }
                Seen::Proceed => {}
            }
            match crate::identity_link::handle_attempt(&deps, &instance_id, &attempt).await {
                crate::identity_link::LinkReply::Silent => {}
                crate::identity_link::LinkReply::Ack(text) => {
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Ack(&text),
                    )
                    .await
                }
                crate::identity_link::LinkReply::Error { code, message } => {
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Error { code, message },
                    )
                    .await
                }
            }
            return;
        }
        Admit::Secret(attempt) => {
            // Sequenced, after record_seen on the message's own key (a duplicate delivery gets Start + End `duplicate_delivery`).
            match record_seen(&deps, &instance_id, &attempt.idem).await {
                Seen::Duplicate => {
                    // #67 (ruling): a duplicate is still a /secret message (interception precedes dedupe); a retried
                    // delivery may have re-stored the text, so it must be deleted too.
                    sink.mark_consumed_secret(&turn_id);
                    respond_duplicate(&sink, &instance_id, &turn_id, &conversation_ref, &bound)
                        .await;
                    return;
                }
                Seen::Failed => {
                    // #67: intercepted as /secret all the same; the adapter's stored copy holds the attempted secret.
                    sink.mark_consumed_secret(&turn_id);
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Error {
                            code: IDENTITY_UNAVAILABLE_CODE,
                            message: IDENTITY_UNAVAILABLE_MESSAGE,
                        },
                    )
                    .await;
                    return;
                }
                Seen::Proceed => {
                    // #67 (D36): the adapter's stored copy of this message holds the attempted secret whether the
                    // store succeeds, is refused (`secret_refused`) or the install is unconfigured.
                    sink.mark_consumed_secret(&turn_id);
                }
            }
            // Spec 5.3: best-effort, declared-only, and it never gates storage.
            let declared = sink.redaction_declared_for_turn_for(&turn_id, &instance_id).await;
            if let Some(native_id) = attempt.native_message_id() {
                let _ = sink.send_redact(&turn_id, &instance_id, &conversation_ref, native_id).await;
            }
            let reply = crate::secrets::chat::handle_attempt(
                secret_chat.as_deref(),
                &deps,
                &instance_id,
                declared,
                attempt,
            )
            .await;
            match reply {
                crate::secrets::chat::SecretReply::Ack(text) => {
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Ack(&text),
                    )
                    .await
                }
                crate::secrets::chat::SecretReply::Refused(message) => {
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Error {
                            code: SECRET_REFUSED_CODE,
                            message: &message,
                        },
                    )
                    .await
                }
            }
            return;
        }
        admit @ (Admit::SelfEraseRequest(_) | Admit::SelfEraseConfirm(_)) => {
            let (confirm, attempt) = match admit {
                Admit::SelfEraseRequest(a) => (false, a),
                Admit::SelfEraseConfirm(a) => (true, a),
                _ => unreachable!(),
            };
            // Sequenced, after record_seen on the message's own key (a duplicate delivery gets Start + End `duplicate_delivery`).
            if !seen_or_reply(&deps, &sink, &instance_id, &turn_id, &conversation_ref, &bound, &attempt.idem).await {
                return;
            }
            use crate::self_erase::{Confirmation, SelfEraseReply};
            let (reply, job) = if confirm {
                match crate::self_erase::handle_confirm(&deps, self_erase.as_deref(), &instance_id, &conversation_ref, &attempt).await {
                    Confirmation::Reply(r) => (r, None),
                    Confirmation::Erase(job) => (SelfEraseReply::Ack(crate::self_erase::ERASING), Some(job)),
                }
            } else {
                (
                    crate::self_erase::handle_request(&deps, self_erase.as_deref(), &instance_id, &conversation_ref, &attempt).await,
                    None,
                )
            };
            let wire = match &reply {
                SelfEraseReply::Ack(t) => Reply::Ack(t),
                SelfEraseReply::Refused(t) => Reply::Error { code: SELF_ERASE_REFUSED_CODE, message: t },
                SelfEraseReply::Unavailable => Reply::Error {
                    code: IDENTITY_UNAVAILABLE_CODE,
                    message: IDENTITY_UNAVAILABLE_MESSAGE,
                },
            };
            // The route is resolved from the identity the erase scrubs, so the final reply is delivered BEFORE any data is touched.
            respond(&sink, &instance_id, &turn_id, &conversation_ref, &bound, wire).await;
            if let Some(job) = job {
                job.start().await;
            }
            return;
        }
        Admit::Notices(attempt) => return notices_reply(&deps, &sink, &instance_id, &turn_id, &conversation_ref, &bound, &attempt).await,
        Admit::Message(m) => m,
    };
    admit::admit_and_run(admit::Entering {
        deps,
        sink,
        instance_id,
        turn_id,
        conversation_ref,
        bound,
        m,
        verified_hash,
        admitted,
        slot,
    })
    .await;
}

/// How [`run_dequeued`] settled a queued turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dequeued {
    /// The gates passed and the turn ran.
    Ran,
    /// A gate (or a shutdown) refused it: the key and the row were released and a coded End sent.
    Released,
    /// The message was cancelled while it waited (row `cancelled`, key kept).
    Cancelled,
    /// A recovered row had no readable payload (row `failed`); never produced by the live waiter path.
    Failed,
    /// The process is shutting down and the queued message was left `queued` with its dedupe key and NO End, for the next process's
    /// startup recovery to run under its original turn id (docs/specs/2026-12-02-v2-runtime-safety.md section 2).
    LeftForRecovery,
    /// Another replica took the row over while this one waited: nothing was written and no End was sent (the new holder settles it).
    Fenced,
}

/// What happens to a queued inbound turn once its wait ended (docs/specs/2026-11-30-v2-durable-turns.md T6): the ONE function the
/// waiter path of `handle_inbound_body` and restart recovery both call with the `Grant` of the slot. Granted: the three dequeue gates
/// (the admitting credential still current, the sender's device identity not needing a re-link, group conversations still admitted),
/// each failing with its coded End after releasing the slot, the key and the row (`released`); then the row goes `queued -> running`
/// and `run_accepted` runs the turn. Not granted: a cancel ends the row `cancelled` (the key stays recorded: R5), a shutdown releases
/// the key and the row. Returns how it settled.
#[allow(clippy::too_many_arguments)]
async fn run_dequeued(
    deps: &Arc<TurnDeps>,
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: String,
    m: Accepted,
    verified_hash: &str,
    grant: crate::turn::control::Grant,
) -> Dequeued {
    match grant {
        // A queued message outlives a revoked credential's session unless re-checked
        // here, BEFORE quota or hooks (G5a final review): the credential
        // that admitted it must still be current. Fail closed on a query error too.
        Ok(guard)
            if !matches!(
                auth::verified_hash_still_current(&deps.pool, instance_id, verified_hash).await,
                Ok(true)
            ) =>
        {
            tracing::warn!(
                instance_id = %instance_id,
                turn_id = %turn_id,
                "ending a queued message: the channel credential that admitted it is no \
                 longer current (revoked, rotated, or not verifiable); slot released"
            );
            drop(guard);
            release_turn_and_seen(deps, instance_id, turn_id, &m.idem).await;
            end_coded(sink, turn_id, SESSION_REVOKED_CODE, SESSION_REVOKED_MESSAGE).await;
            Dequeued::Released
        }
        Ok(guard) if device::owner_needs_relink(&deps.pool, instance_id, m.weak_sender.as_deref()).await => {
            tracing::warn!(instance_id = %instance_id, turn_id = %turn_id,
                "ending a queued message: its sender's device identity needs a re-link; slot released");
            drop(guard);
            release_turn_and_seen(deps, instance_id, turn_id, &m.idem).await;
            end_coded(sink, turn_id, IDENTITY_NEEDS_RELINK_CODE, IDENTITY_NEEDS_RELINK_MESSAGE).await;
            Dequeued::Released
        }
        Ok(guard) if group_refused_now(&deps.pool, instance_id, m.conversation_kind).await => {
            tracing::warn!(instance_id = %instance_id, turn_id = %turn_id,
                "ending a queued message: group conversations are no longer admitted on this instance; slot released");
            drop(guard);
            release_turn_and_seen(deps, instance_id, turn_id, &m.idem).await;
            end_coded(sink, turn_id, GROUP_TOOLS_DISABLED_CODE, GROUP_TOOLS_DISABLED_MESSAGE).await;
            Dequeued::Released
        }
        Ok(guard) => {
            // A queued message ran behind a live turn of its conversation: the conversation row exists already. The turn row
            // goes `queued -> running` now that the slot is held and the dequeue gates passed (T4).
            crate::turn::durable::mark_running(deps, turn_id).await;
            run_accepted(deps, sink, instance_id, turn_id, conversation_ref, m, guard, None).await;
            Dequeued::Ran
        }
        Err(Denied::Cancelled(by)) => {
            // An explicitly cancelled message must not be resurrected by an adapter
            // replay: its key stays recorded (it was recorded at admission).
            crate::turn::durable::end_row(deps, turn_id, kubeclaw_store::turn::EndReason::Cancelled).await;
            audit_turn_cancel(&deps.pool, turn_id, &by).await;
            end_coded(sink, turn_id, TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE).await;
            Dequeued::Cancelled
        }
        Err(Denied::Fenced) => {
            tracing::info!(instance_id = %instance_id, turn_id = %turn_id, "a queued message's row is held elsewhere; not running it here");
            Dequeued::Fenced
        }
        Err(Denied::Shutdown) => {
            if queued_left_for_recovery(deps, turn_id).await {
                // Nothing is written: the row stays `queued` with its recorded key, so the next process's startup recovery runs it
                // under its original id; no End (the adapter's Start stays open until it reattaches and the turn runs there).
                tracing::info!(instance_id = %instance_id, turn_id = %turn_id, "shutdown: a queued message is left for the next process");
                return Dequeued::LeftForRecovery;
            }
            release_turn_and_seen(deps, instance_id, turn_id, &m.idem).await;
            end_coded(sink, turn_id, crate::turn::TURN_ERROR_CODE, crate::turn::TURN_ERROR_MESSAGE).await;
            Dequeued::Released
        }
    }
}

/// T6: runs one RECOVERED queued inbound row. `row.payload` is the stored `Accepted`; the turn is bound to its instance under its
/// ORIGINAL id (so its Start and End carry it) and its Start correlation restored from the payload (the raw idempotency key is not
/// stored, only its scoped hash, so the key field stays empty; the native id is restored). No session is pinned: the session that sent
/// the message is gone, frames go to whichever session of the instance is attached or are buffered. Then `run_dequeued` with the
/// `grant` recovery's admission produced. Returns how it settled.
pub(crate) async fn run_recovered_inbound(
    deps: &Arc<TurnDeps>,
    sink: &RegistryOutboundSink,
    row: kubeclaw_store::turn::TurnRow,
    grant: crate::turn::control::Grant,
) -> Dequeued {
    let turn_id = row.id.to_string();
    let Some(payload) = row.payload.and_then(|v| serde_json::from_value::<crate::turn::durable::InboundTurnPayload>(v).ok()) else {
        tracing::error!(turn_id = %turn_id, "a recovered queued turn has no readable payload; ending it");
        // Defence in depth only (recovery checks the payload before it resumes a row): the row ends `failed`, not `cancelled`.
        drop(grant);
        crate::turn::durable::end_row(deps, &turn_id, kubeclaw_store::turn::EndReason::Failed).await;
        return Dequeued::Failed;
    };
    let (m, verified_hash) = Accepted::from_payload(payload);
    sink.bind_turn(&turn_id, &row.channel_instance_id);
    sink.set_start_meta(&turn_id, sink::StartMeta::reply("", &m.native_message_id));
    let settled = run_dequeued(deps, sink, &row.channel_instance_id, &turn_id, row.conversation_ref, m, &verified_hash, grant).await;
    sink.forget_turn(&turn_id);
    settled
}

/// Spec 2 (runtime safety): whether a queued inbound turn denied by the shutdown stays `queued` for the next process. All must hold: the
/// recovery max age exceeds the 120 s margin, the turn has a durable row that is still `queued` (its dedupe key was recorded with it, in
/// the admission transaction), and its age is within `max age - 120 s` ([`crate::turn::control::queued_survives_restart`]). A failed
/// read says no (the old release path).
async fn queued_left_for_recovery(deps: &TurnDeps, turn_id: &str) -> bool {
    let max_age = deps.turn_control.restart_policy().recovery_max_age;
    if max_age <= crate::turn::control::RESTART_MARGIN {
        return false;
    }
    let Some(id) = crate::turn::durable::turn_uuid(turn_id) else { return false };
    match kubeclaw_store::turn::get(&deps.pool, id).await {
        Ok(Some(row)) => {
            row.kind == kubeclaw_store::turn::TurnKind::Inbound
                && row.state == kubeclaw_store::turn::TurnState::Queued
                && crate::turn::control::queued_survives_restart(max_age, chrono::Utc::now() - row.created_at)
        }
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %turn_id, "shutdown: reading a queued turn's row failed; releasing it");
            false
        }
    }
}

/// Releases a recorded dedupe key for a queued message that never ran, so the adapter's replay is not dropped, AND ends its `turn` row
/// `released` in the same transaction (T3): a released key can never be recovered and run twice. Without a key only the row is ended.
/// A failed release is logged, never propagated. (If the process dies first the key stays recorded and the row stays unfinished:
/// recovery settles it. An accepted window, spec 7.)
async fn release_turn_and_seen(deps: &TurnDeps, instance_id: &str, turn_id: &str, idem: &Option<String>) {
    match (idem, crate::turn::durable::turn_uuid(turn_id)) {
        (Some(key), Some(id)) => {
            let released = async {
                let f = crate::turn::durable::fence_of(deps, turn_id).unwrap_or_else(|| kubeclaw_store::fence::Fence::fresh(id, deps.background.instance_id()));
                let mut tx = deps.pool.begin().await?;
                kubeclaw_store::turn::release_inbound_turn(&mut tx, instance_id, key, &f)
                    .await
                    .map_err(kubeclaw_store::fence::FenceError::into_sqlx)?;
                tx.commit().await
            }
            .await;
            if let Err(e) = released {
                tracing::error!(error = %e, instance_id = %instance_id, dedupe_key = %key, "releasing a queued message's dedupe key failed");
            }
        }
        // A turn id that is not a uuid has no row: only the key is released.
        (Some(key), None) => {
            if let Err(e) = kubeclaw_store::inbound::release_inbound_seen(&deps.pool, instance_id, key).await {
                tracing::error!(error = %e, instance_id = %instance_id, dedupe_key = %key, "releasing a queued message's dedupe key failed");
            }
        }
        (None, _) => crate::turn::durable::end_row(deps, turn_id, kubeclaw_store::turn::EndReason::Released).await,
    }
}

/// A pre-turn failure of `run_accepted` (M2d (a)): the turn never started. With a key the key is released and the row ends `released`
/// in one transaction (the key is free again, so the row must never be recovered); without one the row ends `failed`.
async fn fail_before_turn(deps: &TurnDeps, instance_id: &str, turn_id: &str, idem: &Option<String>) {
    if idem.is_some() {
        release_turn_and_seen(deps, instance_id, turn_id, idem).await;
    } else {
        // No key to free, so there is nothing a replay could duplicate: the turn simply failed before it started (`failed`), where
        // `release_turn_and_seen` (a gate refusal or a shutdown of a QUEUED message, keyless too) says `released`: the message was
        // never run and is to be resent.
        crate::turn::durable::end_row(deps, turn_id, kubeclaw_store::turn::EndReason::Failed).await;
    }
}

/// Steps 12-13 of spec §4.2: conversation load/create, then `run_turn`, holding the slot
/// until it returns (the guard is dropped last: after `on_turn_post` and the live-turn
/// guard). The dedupe-key lifetime rules of M2d (a pre-turn failure releases the key; a
/// turn that has started never does) are unchanged.
#[allow(clippy::too_many_arguments)]
async fn run_accepted(
    deps: &Arc<TurnDeps>,
    sink: &RegistryOutboundSink,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: String,
    m: Accepted,
    guard: SlotGuard,
    ensure: Option<gate::EnsureToken>,
) {
    let _slot = guard;
    // Dropped as soon as the conversation row is ensured (or on any early return / unwind): see `handle_roster`.
    let mut ensure = ensure;
    // Only this admitted-message path creates a conversation; originated turns (schedules, task deliveries) use the
    // non-creating `load_conversation` (spec D44) and can never produce a NULL-owner re-creation.
    let conversation = match kubeclaw_store::conversation::claim_or_load(
        &deps.pool,
        instance_id,
        &conversation_ref,
        m.principal.0,
        m.claim,
    )
    .await
    {
        Ok(kubeclaw_store::conversation::Claimed::Owned(row)) => {
            // The admitted-message path only (an Inbound refused by dm_only, /secret, ownership or an inactive principal never gets
            // here). A failed write is logged and the turn proceeds: a missing write only makes the claim more conservative or
            // stale, never `direct` by mistake. NB: a guard that refuses INSIDE `run_turn` runs after this write, so such a
            // message still records the kind (the conversation row already exists by now).
            if let Err(e) =
                kubeclaw_store::conversation::record_kind(&deps.pool, row.id, m.conversation_kind).await
            {
                tracing::warn!(error = %e, instance_id = %instance_id, "recording the conversation kind failed; the claim stays conservative");
            }
            row.id
        }
        Ok(claimed @ (kubeclaw_store::conversation::Claimed::NotOwned
        | kubeclaw_store::conversation::Claimed::PrincipalInactive)) => {
            // Authoritative (the admission fast path can lose a race): the turn never started, so release the key and refuse.
            fail_before_turn(deps, instance_id, turn_id, &m.idem).await;
            // An inactive (disabled/erased) principal gets the same refusal the verify-time disabled check gives.
            let (code, message) = if claimed == kubeclaw_store::conversation::Claimed::PrincipalInactive {
                (IDENTITY_INVALID_CODE, IDENTITY_INVALID_MESSAGE)
            } else {
                (CONVERSATION_NOT_OWNED_CODE, CONVERSATION_NOT_OWNED_MESSAGE)
            };
            end_coded(sink, turn_id, code, message).await;
            return;
        }
        Err(e) => {
            // (a) pre-turn failure: release the key so a legitimate redelivery is not
            // permanently dropped. A failed release is logged, never masks the error.
            fail_before_turn(deps, instance_id, turn_id, &m.idem).await;
            tracing::error!(error = %e, instance_id = %instance_id, "loading conversation failed");
            end_coded(
                sink,
                turn_id,
                SETUP_FAILED_CODE,
                "loading conversation failed",
            )
            .await;
            return;
        }
    };
    drop(ensure.take());
    crate::turn::durable::set_conversation(deps, turn_id, conversation.0).await;
    let ctx = TurnContext {
        started_via: None,
        kind: crate::turn::TurnKind::Inbound,
        origin: crate::secrets::resolve::TurnOrigin { direct: m.direct },
        conversation,
        principal: m.principal,
        channel_instance: instance_id.to_string(),
        conversation_ref,
        turn_id: TurnId(turn_id.to_string()),
        native_identity: storable_native_identity(m.native_identity),
        native_message_id: storable_native_message_id(m.native_message_id),
    };
    if let Err(e) = run_turn(deps, ctx, Some(m.text), m.attachments).await {
        if kubeclaw_store::fence::is_fenced(&e) {
            // HA-D2: another process holds the turn's row; it wrote and sent nothing more and the new owner settles it.
            tracing::info!(turn_id = %turn_id, "the turn was fenced: another process holds its row");
            return;
        }
        // `run_turn` only returns Err if its own terminal `send_end` failed to send.
        tracing::error!(error = %e, "run_turn's own terminal delivery failed");
    }
}

/// The verifier chosen for an instance and how it was chosen.
pub(crate) struct InstanceVerifier {
    pub(crate) verifier: Arc<crate::auth::OidcVerifier>,
    /// The instance's own `oidc` override picked it (not the install-wide verifier).
    #[cfg_attr(not(test), allow(dead_code))] // read by the unit test of the choice
    pub(crate) via_override: bool,
    /// Tokens it verifies may carry groups into admission, provisioning and reconciliation: always true for the install-wide
    /// verifier, the override's `groups` member otherwise.
    pub(crate) groups_allowed: bool,
}

/// Instances whose stored override was refused at verify time and already logged, so a busy instance logs the WARN once.
static OVERRIDE_REFUSAL_LOGGED: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

/// The issuer rules applied to an already stored override: what is wrong with it, if anything (a row that now names an install issuer,
/// another instance's issuer or a malformed one gets no verifier).
async fn override_violation(deps: &TurnDeps, instance_id: &str, issuer: &str) -> anyhow::Result<Option<crate::oidc_issuer::IssuerProblem>> {
    let others = kubeclaw_store::registry::other_override_issuers(&deps.pool, instance_id).await?;
    Ok(crate::oidc_issuer::override_issuer_problem(issuer, &deps.reserved_oidc_issuers, &others))
}

/// Logs the WARN for a refused override, once per instance per process, so a busy instance does not repeat it.
fn warn_refused_override_once(instance_id: &str, problem: &crate::oidc_issuer::IssuerProblem) {
    let first = OVERRIDE_REFUSAL_LOGGED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Default::default)
        .insert(instance_id.to_string());
    if first {
        tracing::warn!(
            instance_id = %instance_id, reason = problem.reason(),
            "the instance's oidc override is refused: its OIDC tokens are rejected until the override is changed or removed"
        );
    }
}

/// An already stored override that breaks the issuer rules is refused: counted on every refusal, logged at WARN once per instance.
async fn refuse_violating_override(deps: &TurnDeps, instance_id: &str, issuer: &str) -> anyhow::Result<()> {
    let Some(problem) = override_violation(deps, instance_id, issuer).await? else {
        return Ok(());
    };
    crate::oidc_issuer::record_refused(&problem, "verify");
    warn_refused_override_once(instance_id, &problem);
    anyhow::bail!("the instance's oidc override is refused: {}", problem.reason())
}

/// At start, one WARN for every channel instance whose stored `oidc` override would be refused when a token is verified (the same text
/// the first refused verification logs), so the operator learns of it before users fail to log in. Best effort: a read failure is logged
/// and skipped; it counts nothing.
pub(crate) async fn warn_refused_overrides(deps: &TurnDeps) {
    let instances = match kubeclaw_store::registry::list_channel_instances(&deps.pool).await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = %e, "could not list channel instances to check their oidc overrides");
            return;
        }
    };
    for instance in instances {
        let Some(issuer) = instance.oidc.as_ref().and_then(|o| o.get("issuer")).and_then(|v| v.as_str()) else {
            continue;
        };
        match override_violation(deps, &instance.id, issuer).await {
            Ok(Some(problem)) => warn_refused_override_once(&instance.id, &problem),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, instance_id = %instance.id, "could not check the instance's oidc override"),
        }
    }
}

/// The verifier for `instance_id`: its own `oidc` override when it has one
/// (cached per issuer/audience/jwks_url), else the install-wide verifier. A
/// malformed or rule-violating stored override fails closed; it never falls back to install-wide.
async fn oidc_verifier_for_instance(
    deps: &TurnDeps,
    instance_id: &str,
) -> anyhow::Result<InstanceVerifier> {
    if let Some(o) =
        kubeclaw_store::registry::channel_instance_oidc(&deps.pool, instance_id).await?
    {
        let field = |k: &str| {
            o.get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("the instance's oidc override lacks {k}"))
        };
        let audience = field("audience")?;
        // The PUT refuses this too; a row stored before the admin audience was configured must fail closed
        // here rather than make a channel ID token a valid admin login.
        if deps.admin_oidc_audience.as_deref() == Some(audience) {
            tracing::warn!(
                instance_id = %instance_id,
                "the instance's oidc override audience equals KUBECLAW_ADMIN_OIDC_AUDIENCE: refusing to verify against it"
            );
            anyhow::bail!("the instance's oidc override audience equals the admin OIDC audience");
        }
        let issuer = field("issuer")?;
        refuse_violating_override(deps, instance_id, issuer).await?;
        return Ok(InstanceVerifier {
            verifier: crate::auth::shared_verifier(issuer, audience, field("jwks_url")?),
            via_override: true,
            groups_allowed: o.get("groups").and_then(|v| v.as_bool()) == Some(true),
        });
    }
    let verifier = deps
        .oidc
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no OIDC verifier is configured for this coordinator"))?;
    Ok(InstanceVerifier { verifier, via_override: false, groups_allowed: true })
}

/// Verifies `signed_payload` as an OIDC ID token and resolves it to a
/// principal (spec §2/§5), provisioning a zero-grant user for a subject
/// never seen before and reconciling its group memberships against the
/// verified issuer.
///
/// Every error path here is a rejection at the call site -- there is no
/// fallback identity this function ever returns on failure, by design (spec
/// §2's binding rule: a failed verification must never downgrade to
/// anonymous).
///
/// `signed_payload` is only ever a byte slice in error messages and log
/// fields elsewhere in this module -- never the token itself, which must
/// never be logged.
async fn verify_and_resolve_oidc_principal(
    deps: &TurnDeps,
    instance_id: &str,
    signed_payload: &[u8],
) -> Result<kubeclaw_store::PrincipalId, (VerifyError, anyhow::Error)> {
    let invalid = |m: &str| {
        (
            VerifyError::Invalid(IDENTITY_INVALID_MESSAGE),
            anyhow::anyhow!("{m}"),
        )
    };
    let unavailable = |m: &str, e: &dyn std::fmt::Display| {
        (VerifyError::Unavailable, anyhow::anyhow!("{m}: {e}"))
    };
    if signed_payload.is_empty() {
        return Err(invalid("no signed_payload was presented"));
    }
    // A malformed/unreadable stored override (or no verifier at all) is an
    // operator-side fault: identity_unavailable, never a fallback to the
    // install-wide verifier.
    let chosen = oidc_verifier_for_instance(deps, instance_id)
        .await
        .map_err(|e| unavailable("selecting the OIDC verifier", &e))?;
    let verifier = chosen.verifier;
    let token = std::str::from_utf8(signed_payload).map_err(|e| {
        (
            VerifyError::Invalid(IDENTITY_INVALID_MESSAGE),
            anyhow::anyhow!("signed_payload is not valid UTF-8: {e}"),
        )
    })?;
    let mut claims = verifier.verify(token).await.map_err(|e| {
        let cause = anyhow::anyhow!("{e}");
        (VerifyError::from(e), cause)
    })?;
    drop_groups_unless_allowed(&mut claims, chosen.groups_allowed, instance_id);

    resolve_oidc_claims(deps, instance_id, claims).await
}

/// Counts the group claims dropped from override-verified tokens.
static OVERRIDE_GROUPS_DROPPED: kubeclaw_metrics::Counter = kubeclaw_metrics::Counter::new(
    "kubeclaw_oidc_override_groups_dropped_total",
    "Tokens verified through a channel instance's own oidc override whose group claims were dropped because the override does not set groups: true.",
);

/// Renders the override group counter (zero until the first drop).
pub fn render_override_groups_dropped(out: &mut String) {
    OVERRIDE_GROUPS_DROPPED.render(out);
}

/// A token verified through an instance's own override carries a group claim only the override's issuer vouches for; unless the
/// override opts in with `groups: true`, the claim is blanked before registration admission (the open-registration and gated
/// rules read `claims.groups`), provisioning and reconciliation can see it.
fn drop_groups_unless_allowed(claims: &mut crate::auth::OidcClaims, groups_allowed: bool, instance_id: &str) {
    if groups_allowed || claims.groups.is_empty() {
        return;
    }
    OVERRIDE_GROUPS_DROPPED.inc();
    tracing::info!(
        instance_id = %instance_id, dropped = claims.groups.len(),
        "dropping the group claims of a token verified through the instance's own oidc override (the override does not set groups: true)"
    );
    claims.groups.clear();
}

/// Everything after a token verified: admission (policy, status, audit) and group reconciliation. Pending, disabled,
/// closed and gate refusals are all `identity_invalid` (R14: the wire never reveals why).
pub(crate) async fn resolve_oidc_claims(
    deps: &TurnDeps,
    instance_id: &str,
    claims: crate::auth::OidcClaims,
) -> Result<kubeclaw_store::PrincipalId, (VerifyError, anyhow::Error)> {
    let via = format!("channel:{instance_id}");
    let principal = match crate::registration::admit(&deps.pool, &claims, &via).await {
        Ok(crate::registration::Admission::Admitted(p)) => p,
        Ok(crate::registration::Admission::Refused) => {
            return Err((
                VerifyError::Invalid(IDENTITY_INVALID_MESSAGE),
                anyhow::anyhow!("sign-in refused by the registration policy or the account status"),
            ))
        }
        Err(e) => {
            return Err((
                VerifyError::Unavailable,
                anyhow::anyhow!("resolving/provisioning the verified OIDC subject: {e}"),
            ))
        }
    };

    // Reconciled against the verified issuer, never a wire field -- a claim
    // can only ever touch memberships sourced from that same issuer (spec
    // §4), so it cannot reach another issuer's or an administrator's grants.
    kubeclaw_store::identity::reconcile_groups(&deps.pool, principal, &claims.issuer, &claims.groups)
        .await
        .map_err(|e| (VerifyError::Unavailable, anyhow::anyhow!("reconciling groups for the verified OIDC subject: {e}")))?;
    Ok(principal)
}

/// Issue #66: the stored dedupe key for `none`/`oidc_jwt`/`adapter_attested` is
/// `hex(sha256("kc-dedupe-v2" || len-prefixed conversation_ref, principal id, native identity, raw key))`,
/// so a key chosen by one sender cannot suppress another conversation's or sender's message.
/// Always 64 hex chars. Fields are u64-BE length-prefixed so `("ab","c")` and `("a","bc")` differ.
/// The wire echo (`OutboundStart.idempotency_key`) stays the adapter's RAW key.
/// `principal` is `Some` only for `oidc_jwt`. On `none`/`adapter_attested` the principal is a
/// function of `native_identity` and CHANGES when that identity is linked (a link-code `YES` links
/// it mid-conversation), so including it would make a redelivery after the link miss its own row.
pub fn scoped_dedupe_key(
    conversation_ref: &str,
    principal: Option<kubeclaw_store::PrincipalId>,
    native_identity: &str,
    raw_key: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"kc-dedupe-v2");
    let principal = principal.map(|p| p.0.to_string()).unwrap_or_default();
    for f in [conversation_ref, principal.as_str(), native_identity, raw_key] {
        h.update((f.len() as u64).to_be_bytes());
        h.update(f.as_bytes());
    }
    format!("{:x}", h.finalize())
}

/// The key `mark_inbound_seen` gates on for this delivery (M2d spec §3-§4,
/// M7): for `matrix_event`, the *verified* event_id -- `signed_payload` as
/// UTF-8, ignoring the adapter's own `idempotency_key` entirely, so a
/// forged idempotency_key on the wire can never collide with (or stand in
/// for) a verified one. Task 4's `auth::matrix::verify_event` is what makes
/// `signed_payload` trustworthy before this ever runs, so invalid UTF-8
/// here means something upstream is already broken (a verified event_id is
/// always UTF-8) -- fix round 1: this is `Err` (fail closed, reject the
/// delivery), never `None`. `None` means "there is nothing to gate on, let
/// it through ungated" -- treating "can't compute a key" as if it meant
/// that would let a corrupted `signed_payload` skip dedupe entirely instead
/// of being refused. Unreachable once Task 4 lands, for the same reason
/// it's unreachable today (`matrix_event` fails closed before this runs).
///
/// For `none`/`oidc_jwt`/`adapter_attested`, `Ok` of `scoped_dedupe_key` over the adapter's
/// `idempotency_key` (issue #66) --
/// except when it's empty, which is `Ok(None)`, not `Ok(Some(""))`: an
/// empty string is not a real key, and every adapter that has never sent
/// one must keep behaving exactly as it did before M7 (no dedupe at all),
/// not have every one of its deliveries collide on the same empty-string
/// row.
fn dedupe_key(
    verification: kubeclaw_store::Verification,
    inbound: &Inbound,
    principal: kubeclaw_store::PrincipalId,
    signed_webhook: Option<&crate::auth::signed_webhook::VerifiedSignedWebhook>,
) -> anyhow::Result<Option<String>> {
    match verification {
        kubeclaw_store::Verification::MatrixEvent => std::str::from_utf8(&inbound.signed_payload)
            .map(|s| Some(s.to_string()))
            .map_err(|e| anyhow::anyhow!("verified matrix event_id is not valid UTF-8: {e}")),
        kubeclaw_store::Verification::None
        | kubeclaw_store::Verification::OidcJwt
        | kubeclaw_store::Verification::AdapterAttested => {
            if inbound.idempotency_key.is_empty() {
                Ok(None)
            } else {
                // Scope rule (Decision 3): conversation_ref + raw key, plus the verified principal
                // (oidc_jwt only) OR native_identity (none/adapter_attested only). Never both: on the
                // weak schemes the principal is derived from native_identity and changes when that
                // identity is linked mid-conversation, which would orphan the row of a redelivery.
                // `native_identity` is unverified on `none`/`adapter_attested` (it is what
                // distinguishes senders there) and unused on `oidc_jwt` (the verified principal
                // already scopes it, and an adapter may send anything in that field).
                let (principal, native) = match verification {
                    kubeclaw_store::Verification::OidcJwt => (Some(principal), ""),
                    _ => (None, inbound.native_identity.as_str()),
                };
                Ok(Some(scoped_dedupe_key(
                    &inbound.conversation_ref,
                    principal,
                    native,
                    &inbound.idempotency_key,
                )))
            }
        }
        // V16 (replaces V5): `sha256_hex(verification_credential ‖
        // signature)` -- never the adapter's own `idempotency_key`, so a
        // forged idempotency_key on the wire can never collide with (or
        // stand in for) the verified replay key. `signed_webhook` is
        // `None` only if the caller forgot to pass the verified context
        // through (a programming error, not a real delivery -- every real
        // `SignedWebhook`-scheme turn already has one by the time this
        // runs, since `handle_inbound_body`'s own arm fails closed before
        // dedupe otherwise) -- that must be a loud `Err`, never a silent
        // `Ok(None)` that would let an unverified delivery through ungated.
        kubeclaw_store::Verification::SignedWebhook => {
            let ctx = signed_webhook.ok_or_else(|| {
                anyhow::anyhow!("dedupe_key called for SignedWebhook with no verified context")
            })?;
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(ctx.verification_credential.as_bytes());
            hasher.update(b"\0");
            // Hash the decoded bytes, never the header text: the verifier
            // accepts hex in either case, so the text is not canonical.
            let decoded = crate::auth::signed_webhook::decode_signature_hex(&ctx.signature)
                .map_err(|e| anyhow::anyhow!("verified signature is not canonical hex: {e}"))?;
            hasher.update(&decoded);
            Ok(Some(format!("{:x}", hasher.finalize())))
        }
    }
}

/// Retention window for `inbound_seen` rows (M2d follow-ups #3), enforced
/// by `run_inbound_pruner` below. Comfortably above both:
/// - Matrix's 1h freshness window (`auth::matrix::MATRIX_EVENT_MAX_AGE`) --
///   a Matrix event older than that is already rejected by verification
///   before it ever reaches the dedupe gate, so its dedupe row is never
///   useful past that point either;
/// - any realistic adapter redelivery window -- the scenario this table
///   exists for in the first place is a reconnect resuming from a stale
///   `since`-style cursor (this module's doc comment / `inbound.rs`'s), and
///   7 days is far beyond any outage an operator would let run before
///   intervening.
///
/// Deliberately NOT a config knob: there is no operational reason to tune
/// this per-deployment, and a fixed constant is one less setting an
/// operator can misconfigure into silently disabling dedupe (too short) or
/// growing the table forever (too long/unset).
pub const INBOUND_SEEN_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

const INBOUND_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Runs `kubeclaw_store::inbound::prune_inbound_seen` on a fixed hourly
/// interval for the life of the process. `inbound_seen` gets one row per
/// verified, deduped inbound delivery and nothing ever deletes them on its
/// own (`release_inbound_seen` only undoes a single failed delivery) -- left
/// unpruned, the table grows without bound for the life of the deployment.
///
/// Mirrors `schedule::run_scheduler`'s shape (spawned the same way, from
/// `bin/kubeclaw-coordinator.rs`): a bare `tokio::time::interval` loop that
/// must never let one bad tick -- an `Err` or a panic -- take the whole
/// loop down. An operator would see nothing wrong if it did (the gRPC port
/// stays up, every other subsystem keeps working) while this table quietly
/// grows forever; the count is logged at `debug` (not `info`, unlike the
/// scheduler's own tick log -- this fires every hour for the life of the
/// process and reports nothing actionable when it succeeds) and, matching
/// `run_scheduler`'s own failure logging, any error or panic is logged at
/// `error` and swallowed, never propagated.
///
/// Reports to the `inbound_pruner` loop (registered when this is called, not when the future is first polled).
pub fn run_inbound_pruner(pool: sqlx::PgPool) -> impl std::future::Future<Output = ()> + Send + 'static {
    crate::supervise::guarded("inbound_pruner", move |handle| async move {
        let mut interval = tokio::time::interval(INBOUND_PRUNE_INTERVAL);
        loop {
            interval.tick().await;
            let tick = AssertUnwindSafe(kubeclaw_store::inbound::prune_inbound_seen(
                &pool,
                INBOUND_SEEN_RETENTION,
            ))
            .catch_unwind()
            .await;
            match tick {
                Ok(Ok(pruned)) => {
                    handle.pass(crate::supervise::PassResult::Ok);
                    tracing::debug!(pruned, "inbound_seen prune tick");
                }
                Ok(Err(e)) => {
                    handle.pass(crate::supervise::PassResult::Failed);
                    tracing::error!(error = %e, "prune_inbound_seen failed")
                }
                Err(panic) => {
                    handle.pass(crate::supervise::PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "PANIC in inbound_seen prune tick -- recovered, pruner continuing to the next tick"
                    )
                }
            }
        }
    })
}

const LINK_CODE_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Hourly `link_code::prune` for the life of the process; same never-die loop shape as `run_inbound_pruner`.
pub fn run_link_code_pruner(pool: sqlx::PgPool) -> impl std::future::Future<Output = ()> + Send + 'static {
    crate::supervise::guarded("link_code_pruner", move |handle| async move {
        let mut interval = tokio::time::interval(LINK_CODE_PRUNE_INTERVAL);
        loop {
            interval.tick().await;
            // A failed lapse sweep is logged and the prune still runs, as before; it makes the pass `failed`.
            let mut sweep_failed = false;
            let tick = AssertUnwindSafe(async {
                if let Err(e) = crate::identity_link::sweep_lapsed(&pool).await {
                    sweep_failed = true;
                    tracing::error!(error = %e, "link_code lapse sweep failed");
                }
                // The pending `/forget-me` confirmations (data governance 5): expired rows are dead weight (`pending` and `consume` ignore them).
                if let Err(e) = kubeclaw_store::self_erase::prune(&pool).await {
                    sweep_failed = true;
                    tracing::error!(error = %e, "self_erase_request prune failed");
                }
                kubeclaw_store::link_code::prune(&pool).await
            })
            .catch_unwind()
            .await;
            match tick {
                Ok(Ok(pruned)) => {
                    handle.pass(if sweep_failed { crate::supervise::PassResult::Failed } else { crate::supervise::PassResult::Ok });
                    tracing::debug!(pruned, "link_code prune tick")
                }
                Ok(Err(e)) => {
                    handle.pass(crate::supervise::PassResult::Failed);
                    tracing::error!(error = %e, "link_code prune failed")
                }
                Err(panic) => {
                    handle.pass(crate::supervise::PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "PANIC in link_code prune tick -- recovered, pruner continuing to the next tick"
                    )
                }
            }
        }
    })
}

#[cfg(test)]
mod override_groups_tests;
#[cfg(test)]
mod post_attach_decision_tests {
    use super::{post_attach_decision, PostAttachDecision};

    #[test]
    fn ok_true_is_kept() {
        assert_eq!(post_attach_decision(&Ok(true)), PostAttachDecision::Keep);
    }

    #[test]
    fn ok_false_revokes_as_stale() {
        assert_eq!(
            post_attach_decision(&Ok(false)),
            PostAttachDecision::RevokeStale
        );
    }

    /// The case a fail-open mutation collapses into `Keep`: a DB error
    /// must revoke, not be treated as "still current". Mutation that must
    /// make this fail: `Err(_) => PostAttachDecision::Keep` in
    /// `post_attach_decision`.
    #[test]
    fn err_revokes_as_a_db_error() {
        assert_eq!(
            post_attach_decision(&Err(anyhow::anyhow!("db blip"))),
            PostAttachDecision::RevokeDbError
        );
    }

    /// The property under test, stated directly: of the three possible
    /// inputs, ONLY `Ok(true)` may keep the session running.
    #[test]
    fn only_ok_true_keeps_the_session() {
        let non_keeping_inputs: [anyhow::Result<bool>; 2] = [Ok(false), Err(anyhow::anyhow!("x"))];
        for input in non_keeping_inputs {
            assert_ne!(post_attach_decision(&input), PostAttachDecision::Keep);
        }
    }
}

#[cfg(test)]
mod dedupe_key_tests {
    use super::dedupe_key;
    use kubeclaw_proto::channel::Inbound;
    use kubeclaw_store::Verification;

    fn inbound(idempotency_key: &str, signed_payload: &[u8]) -> Inbound {
        Inbound {
            conversation_ref: "conv".to_string(),
            native_identity: "native".to_string(),
            text: "hi".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: idempotency_key.to_string(),
            ts: 0,
            signed_payload: signed_payload.to_vec(),
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        }
    }

    fn pid(n: u128) -> kubeclaw_store::PrincipalId {
        kubeclaw_store::PrincipalId(uuid::Uuid::from_u128(n))
    }

    fn key(v: Verification, i: &Inbound, p: u128) -> Option<String> {
        dedupe_key(v, i, pid(p), None).unwrap()
    }

    fn in_conv(conv: &str, native: &str, k: &str) -> Inbound {
        let mut i = inbound(k, &[]);
        i.conversation_ref = conv.to_string();
        i.native_identity = native.to_string();
        i
    }

    const SCOPED: [Verification; 3] = [
        Verification::None,
        Verification::OidcJwt,
        Verification::AdapterAttested,
    ];

    #[test]
    fn same_raw_key_in_different_conversations_gives_different_stored_keys() {
        for v in SCOPED {
            assert_ne!(
                key(v, &in_conv("c1", "n", "k"), 1),
                key(v, &in_conv("c2", "n", "k"), 1),
                "{v:?}"
            );
        }
    }

    #[test]
    fn oidc_jwt_different_principals_in_one_conversation_give_different_keys() {
        let i = in_conv("c", "n", "k");
        assert_ne!(
            key(Verification::OidcJwt, &i, 1),
            key(Verification::OidcJwt, &i, 2)
        );
    }

    #[test]
    fn none_and_adapter_attested_ignore_the_principal_so_linking_mid_flight_keeps_the_key() {
        for v in [Verification::None, Verification::AdapterAttested] {
            let i = in_conv("c", "alice", "k");
            assert_eq!(key(v, &i, 1), key(v, &i, 2), "{v:?}");
        }
    }

    #[test]
    fn none_and_adapter_attested_scope_by_native_identity() {
        for v in [Verification::None, Verification::AdapterAttested] {
            assert_ne!(
                key(v, &in_conv("c", "alice", "k"), 1),
                key(v, &in_conv("c", "bob", "k"), 1),
                "{v:?}"
            );
        }
    }

    #[test]
    fn oidc_jwt_ignores_native_identity() {
        assert_eq!(
            key(Verification::OidcJwt, &in_conv("c", "alice", "k"), 1),
            key(Verification::OidcJwt, &in_conv("c", "anything", "k"), 1)
        );
    }

    #[test]
    fn the_scoped_key_is_stable_and_always_64_hex_chars() {
        for v in SCOPED {
            let i = in_conv("c", "n", "k");
            assert_eq!(key(v, &i, 1), key(v, &i, 1));
            for raw in ["k", &"x".repeat(5000)] {
                let k = key(v, &in_conv("c", "n", raw), 1).unwrap();
                assert_eq!(k.len(), 64);
                assert!(k.chars().all(|c| c.is_ascii_hexdigit()));
            }
        }
    }

    #[test]
    fn field_encoding_is_unambiguous() {
        let a = key(Verification::None, &in_conv("ab", "n", "c"), 1);
        let b = key(Verification::None, &in_conv("a", "n", "bc"), 1);
        assert_ne!(a, b);
        let a = key(Verification::None, &in_conv("c", "ab", "c"), 1);
        let b = key(Verification::None, &in_conv("c", "a", "bc"), 1);
        assert_ne!(a, b);
    }

    #[test]
    fn an_empty_raw_key_is_no_dedupe_on_every_scoped_scheme() {
        for v in SCOPED {
            assert_eq!(key(v, &inbound("", &[]), 1), None, "{v:?}");
        }
    }

    #[test]
    fn the_stored_key_is_never_the_raw_key() {
        for v in SCOPED {
            assert_ne!(key(v, &inbound("k1", &[]), 1), Some("k1".to_string()));
        }
    }

    #[test]
    fn matrix_event_scheme_uses_the_signed_payload_as_utf8_ignoring_idempotency_key() {
        assert_eq!(
            dedupe_key(
                Verification::MatrixEvent,
                &inbound("adapter-sent-this-ignored", b"$event-id-123"),
                pid(1),
                None
            )
            .unwrap(),
            Some("$event-id-123".to_string())
        );
    }

    /// Fix round 1: invalid UTF-8 in a `matrix_event` `signed_payload` must
    /// fail closed (reject the delivery) rather than silently return `None`
    /// (no dedupe, let it through ungated).
    #[test]
    fn matrix_event_scheme_with_invalid_utf8_signed_payload_fails_closed() {
        assert!(dedupe_key(
            Verification::MatrixEvent,
            &inbound("k3", &[0xff, 0xfe]),
            pid(1),
            None
        )
        .is_err());
    }

    #[test]
    fn signed_webhook_scheme_dedupes_on_credential_and_signature_ignoring_idempotency_key() {
        let ctx = crate::auth::signed_webhook::VerifiedSignedWebhook {
            principal: kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
            text: "hi".to_string(),
            verification_credential: "cred-1".to_string(),
            signature: "deadbeef".to_string(),
        };
        let key1 = dedupe_key(
            Verification::SignedWebhook,
            &inbound("adapter-claim-ignored", &[]),
            pid(1),
            Some(&ctx),
        )
        .unwrap();
        let key2 = dedupe_key(
            Verification::SignedWebhook,
            &inbound("different-claim", &[]),
            pid(1),
            Some(&ctx),
        )
        .unwrap();
        assert_eq!(
            key1, key2,
            "the dedupe key must depend only on credential+signature, not idempotency_key"
        );
        assert!(key1.is_some());
    }

    fn signed_ctx(signature: &str, credential: &str) -> crate::auth::signed_webhook::VerifiedSignedWebhook {
        crate::auth::signed_webhook::VerifiedSignedWebhook {
            principal: kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
            text: "hi".to_string(),
            verification_credential: credential.to_string(),
            signature: signature.to_string(),
        }
    }

    fn signed_key(signature: &str, credential: &str) -> Option<String> {
        dedupe_key(
            Verification::SignedWebhook,
            &inbound("k", &[]),
            pid(1),
            Some(&signed_ctx(signature, credential)),
        )
        .unwrap()
    }

    #[test]
    fn dedupe_key_is_case_independent() {
        let lower = signed_key("deadbeef00ff", "c");
        assert!(lower.is_some());
        assert_eq!(lower, signed_key("DEADBEEF00FF", "c"));
        assert_eq!(lower, signed_key("DeadBeef00fF", "c"));
        // Not over-merged: another signature or another credential differs.
        assert_ne!(lower, signed_key("deadbeef00fe", "c"));
        assert_ne!(lower, signed_key("deadbeef00ff", "d"));
    }

    #[test]
    fn dedupe_key_refuses_a_non_hex_signature() {
        for bad in ["", "abc", "zz"] {
            assert!(dedupe_key(
                Verification::SignedWebhook,
                &inbound("k", &[]),
                pid(1),
                Some(&signed_ctx(bad, "c")),
            )
            .is_err());
        }
    }

    #[test]
    fn signed_webhook_scheme_with_no_context_is_an_error_not_a_silent_none() {
        // Fail-closed positive control: dedupe_key must never silently skip
        // dedupe for signed_webhook just because the caller forgot to pass
        // the verified context.
        assert!(dedupe_key(Verification::SignedWebhook, &inbound("k", &[]), pid(1), None).is_err());
    }
}

#[cfg(test)]
mod session_guard_tests {
    use super::*;
    use crate::channel::registry::RouteOutcome;
    use kubeclaw_proto::channel::{Features, OutboundEnd};

    /// A panic after `attach` (recovered by `handle_connection`'s
    /// `catch_unwind`) must not leak the session entry or leave a dead
    /// sender looking live.
    #[tokio::test]
    async fn a_panic_after_attach_still_disconnects_the_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(4);
        let r2 = registry.clone();
        let result = AssertUnwindSafe(async move {
            let (token, local) =
                r2.attach_session("chan-1".to_string(), Features::default(), tx, "h".into());
            let _guard = SessionGuard {
                registry: r2.clone(),
                instance_id: "chan-1".to_string(),
                token,
                local,
            };
            assert_eq!(r2.live_session_count("chan-1"), 1);
            panic!("boom after attach");
        })
        .catch_unwind()
        .await;
        assert!(result.is_err());
        assert_eq!(registry.live_session_count("chan-1"), 0);
        let outcome = registry.route_end(
            "chan-1",
            OutboundEnd {
                turn_id: "t".into(),
                text: "x".into(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        );
        assert_eq!(outcome, RouteOutcome::Buffered);
    }

    /// Dropping the guard of a registered session removes its `channel_session` row (HA R9).
    #[tokio::test]
    async fn a_dropped_session_unregisters_its_row() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        kubeclaw_test_support::fixtures::insert_channel(&pool, "chan-1", "none").await;
        // The session proves this credential, which it must still match when it registers.
        let hash = "ab".repeat(32);
        sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'chan-1'")
            .bind(&hash)
            .execute(&pool)
            .await
            .unwrap();
        let me = uuid::Uuid::new_v4();
        kubeclaw_store::coordinator_instance::register(
            &pool,
            &kubeclaw_store::coordinator_instance::NewInstance {
                id: me,
                pod_name: "p".into(),
                pod_ip: "10.0.0.7".into(),
                gateway_port: 1,
                admin_port: 2,
                grpc_port: 3,
                tls: false,
                binary_version: "0.1.0".into(),
                schema_version: 117,
                mode: "active".into(),
            },
        )
        .await
        .unwrap();
        let registry = Arc::new(ConnectionRegistry::new());
        let presence = presence::SessionPresence::new(pool.clone(), me);
        registry.set_presence(presence.clone());
        let (tx, _rx) = mpsc::channel(4);
        let (token, local) =
            presence::attach_registered(&registry, &tx, "chan-1", Features::default(), &hash)
                .await
                .unwrap();
        let row = presence.uuid_of(local).unwrap();
        assert!(kubeclaw_store::channel_session::exists(&pool, row).await.unwrap());
        drop(SessionGuard {
            registry: registry.clone(),
            instance_id: "chan-1".to_string(),
            token,
            local,
        });
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while kubeclaw_store::channel_session::exists(&pool, row).await.unwrap() {
            assert!(tokio::time::Instant::now() < end, "the row was not removed");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(registry.live_session_count("chan-1"), 0);
        assert!(presence.uuid_of(local).is_none());
    }

    /// The session future being dropped mid-await (aborted task) also cleans up.
    #[tokio::test]
    async fn dropping_the_session_future_disconnects_the_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(4);
        let r2 = registry.clone();
        let handle = tokio::spawn(async move {
            let (token, local) =
                r2.attach_session("chan-1".to_string(), Features::default(), tx, "h".into());
            let _guard = SessionGuard {
                registry: r2.clone(),
                instance_id: "chan-1".to_string(),
                token,
                local,
            };
            std::future::pending::<()>().await;
        });
        while registry.live_session_count("chan-1") == 0 {
            tokio::task::yield_now().await;
        }
        handle.abort();
        let _ = handle.await;
        assert_eq!(registry.live_session_count("chan-1"), 0);
    }
}

#[cfg(test)]
mod prepare_admit_tests {
    use super::{resolve_oidc_claims, VerifyError, IDENTITY_INVALID_MESSAGE};
    use crate::turn::{OutboundRich, OutboundSink, TurnDeps};
    use std::collections::HashMap;
    use std::sync::Arc;

    struct NullSink;
    #[async_trait::async_trait]
    impl OutboundSink for NullSink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            _t: &str,
            _text: &str,
            _error: Option<String>,
            _rich: OutboundRich,
        ) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    pub(super) fn deps(pool: &sqlx::PgPool) -> TurnDeps {
        TurnDeps {
            services: Default::default(),
            usage: Default::default(),
            egress_tag_grace: Default::default(),
            background: Arc::new(crate::task::background::BackgroundJobs::new(
                crate::config::BackgroundConfig::default(),
            )),
            pool: pool.clone(),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            llm: Arc::new(crate::llm::FakeLlm::scripted(vec![])),
            jobs: Arc::new(crate::jobs::FakeJobRunner::new(HashMap::new())),
            outbound: Arc::new(NullSink),
            builtins: vec![],
            capabilities: Arc::new(crate::capability::FakeCapability::new(
                vec![],
                HashMap::new(),
            )),
            keyring: None,
            capability_token_ttl: std::time::Duration::from_secs(60),
            identity_token_max_bytes: crate::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
            model: "m".into(),
            context_window_tokens: 200_000,
            max_output_tokens: 4096,
            thinking_budget: None,
            large_attachment_max_bytes: 5_242_880,
            pending_attachments: Default::default(),
            default_system_prompt: None,
            live_turns: Default::default(),
            turn_control: Default::default(),
            oidc: None,
            admin_oidc_audience: None,
            reserved_oidc_issuers: Vec::new(),
            matrix: None,
            signed_webhook: None,
            health: crate::capability::health::CapabilityHealth::disabled(),
        }
    }

    /// R14 + R15 on the channel path: closed / gate / pending / disabled are all the SAME `identity_invalid` message; a
    /// control (open, active user) resolves a principal.
    #[tokio::test]
    async fn resolve_oidc_claims_refuses_every_cause_with_one_generic_wire_message() {
        use kubeclaw_store::registration_policy::{put, RegistrationMode, RegistrationPolicy};
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let deps = deps(&pool);
        let claims = |sub: &str| crate::auth::OidcClaims {
            issuer: "https://idp".into(), subject: sub.into(), email: Some("a@corp".into()),
            groups: vec!["staff".into()], email_verified: true,
        };
        let policy = |mode, groups: &[&str]| RegistrationPolicy { mode, allowed_groups: groups.iter().map(|s| s.to_string()).collect(), allowed_email_domains: vec![], pending_max: 100 };
        let wire = |r: Result<kubeclaw_store::PrincipalId, (VerifyError, anyhow::Error)>| match r {
            Err((VerifyError::Invalid(m), _)) => m,
            other => panic!("expected the generic invalid refusal, got {other:?}"),
        };
        // control: open admits
        put(&pool, &policy(RegistrationMode::Open, &[]), uuid::Uuid::new_v4()).await.unwrap();
        let ok = resolve_oidc_claims(&deps, "web", claims("active-user")).await.expect("open admits");
        // closed
        put(&pool, &policy(RegistrationMode::Closed, &[]), uuid::Uuid::new_v4()).await.unwrap();
        let closed = wire(resolve_oidc_claims(&deps, "web", claims("new-1")).await);
        // gate
        put(&pool, &policy(RegistrationMode::Open, &["admins"]), uuid::Uuid::new_v4()).await.unwrap();
        let gate = wire(resolve_oidc_claims(&deps, "web", claims("new-2")).await);
        // pending (new) and pending (existing)
        put(&pool, &policy(RegistrationMode::Approval, &[]), uuid::Uuid::new_v4()).await.unwrap();
        let held = wire(resolve_oidc_claims(&deps, "web", claims("new-3")).await);
        let still = wire(resolve_oidc_claims(&deps, "web", claims("new-3")).await);
        // disabled
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(ok.0).execute(&pool).await.unwrap();
        let disabled = wire(resolve_oidc_claims(&deps, "web", claims("active-user")).await);
        for m in [closed, gate, held, still, disabled] {
            assert_eq!(m, IDENTITY_INVALID_MESSAGE);
        }
        let via: Vec<String> = sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource LIKE 'registration:%'").fetch_all(&pool).await.unwrap();
        assert!(!via.is_empty() && via.iter().all(|v| v == "channel:web"));
    }
}

#[cfg(test)]
mod override_verifier_tests {
    use super::*;
    use crate::oidc_issuer::{refused_count, reserved_issuers};

    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    async fn seed(pool: &sqlx::PgPool, id: &str, oidc: Option<serde_json::Value>) {
        sqlx::query("INSERT INTO channel_instance (id, type, config, oidc) VALUES ($1, 'web', '{}'::jsonb, $2)")
            .bind(id)
            .bind(oidc)
            .execute(pool)
            .await
            .unwrap();
    }

    fn o(issuer: &str) -> serde_json::Value {
        serde_json::json!({"issuer": issuer, "audience": "tenant", "jwks_url": "https://idp.example/jwks"})
    }

    /// A stored override that now breaks the rules (an install issuer, another instance's issuer, a malformed one) gets no verifier,
    /// the instance's OIDC tokens are rejected as unverifiable, the counter moves and one WARN line is written per instance; a
    /// legitimate override still gets its verifier and reports how it was chosen.
    #[tokio::test]
    async fn a_stored_override_that_violates_the_rules_gets_no_verifier() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        sqlx::query(
            "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
             VALUES ('web', $1, 'brokered', 'none', '{}'::jsonb)",
        )
        .bind(format!("ghcr.io/x/web@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
        let mut deps = super::prepare_admit_tests::deps(&pool);
        deps.reserved_oidc_issuers = reserved_issuers(Some("https://install.example"), Some("https://admin.example"));
        seed(&pool, "v-install", Some(o("HTTPS://Install.Example:443//"))).await;
        seed(&pool, "v-admin", Some(o("https://admin.example/"))).await;
        seed(&pool, "v-dup1", Some(o("https://dup.example"))).await;
        seed(&pool, "v-dup2", Some(o("https://dup.example/"))).await;
        seed(&pool, "v-bad", Some(o("https://bad.example/?x=1"))).await;
        seed(&pool, "v-ok", Some(o("https://ok.example"))).await;
        seed(&pool, "v-ok-groups", Some({ let mut v = o("https://ok2.example"); v["groups"] = serde_json::json!(true); v })).await;

        let sink = Sink::default();
        let sub = tracing_subscriber::fmt().with_writer(sink.clone()).with_ansi(false).finish();
        let _default = tracing::subscriber::set_default(sub);
        for (id, reason) in [
            ("v-install", "install_issuer"),
            ("v-admin", "admin_issuer"),
            ("v-dup1", "shared_issuer"),
            ("v-dup2", "shared_issuer"),
            ("v-bad", "malformed_issuer"),
        ] {
            let before = refused_count(reason, "verify");
            assert!(oidc_verifier_for_instance(&deps, id).await.is_err(), "{id}");
            // A second attempt is refused and counted again, but not logged again.
            assert!(oidc_verifier_for_instance(&deps, id).await.is_err(), "{id}");
            assert!(refused_count(reason, "verify") >= before + 2, "{id}: counter");
            // The instance's tokens are rejected as unverifiable.
            match verify_and_resolve_oidc_principal(&deps, id, b"a.b.c").await {
                Err((VerifyError::Unavailable, _)) => {}
                other => panic!("{id}: expected unavailable, got {other:?}"),
            }
            let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
            let warns = text.lines().filter(|l| l.contains("WARN") && l.contains(&format!("instance_id={id}"))).count();
            assert_eq!(warns, 1, "{id}: one WARN line per instance: {text}");
        }
        let v = oidc_verifier_for_instance(&deps, "v-ok").await.expect("a distinct issuer is accepted");
        assert!(v.via_override && !v.groups_allowed);
        let v = oidc_verifier_for_instance(&deps, "v-ok-groups").await.expect("a distinct issuer is accepted");
        assert!(v.via_override && v.groups_allowed);
    }

    /// At start every instance whose stored override would be refused gets one WARN (the same text as the verify-time one); the instances
    /// with a legitimate override and the instances without one get none.
    #[tokio::test]
    async fn start_warns_once_for_each_instance_whose_override_would_be_refused() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        sqlx::query(
            "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
             VALUES ('web', $1, 'brokered', 'none', '{}'::jsonb)",
        )
        .bind(format!("ghcr.io/x/web@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
        let mut deps = super::prepare_admit_tests::deps(&pool);
        deps.reserved_oidc_issuers = reserved_issuers(Some("https://start-install.example"), None);
        seed(&pool, "s-install", Some(o("https://start-install.example/"))).await;
        seed(&pool, "s-dup1", Some(o("https://start-dup.example"))).await;
        seed(&pool, "s-dup2", Some(o("https://start-dup.example/"))).await;
        seed(&pool, "s-bad", Some(o("https://start-bad.example/?x=1"))).await;
        seed(&pool, "s-ok", Some(o("https://start-ok.example"))).await;
        seed(&pool, "s-none", None).await;

        let sink = Sink::default();
        let sub = tracing_subscriber::fmt().with_writer(sink.clone()).with_ansi(false).finish();
        let _default = tracing::subscriber::set_default(sub);
        warn_refused_overrides(&deps).await;
        warn_refused_overrides(&deps).await;
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let warns = |id: &str| text.lines().filter(|l| l.contains("WARN") && l.contains(&format!("instance_id={id}")) && l.contains("oidc override is refused")).count();
        for id in ["s-install", "s-dup1", "s-dup2", "s-bad"] {
            assert_eq!(warns(id), 1, "{id}: one WARN, however often start checks: {text}");
        }
        for id in ["s-ok", "s-none"] {
            assert_eq!(warns(id), 0, "{id}: nothing to warn about: {text}");
        }
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::{may_claim, CONVERSATION_NOT_OWNED_CODE, CONVERSATION_NOT_OWNED_MESSAGE};

    #[test]
    fn the_owner_refusal_text_is_fixed_and_never_names_an_owner() {
        assert_eq!(CONVERSATION_NOT_OWNED_CODE, "conversation_not_owned");
        assert_eq!(
            CONVERSATION_NOT_OWNED_MESSAGE,
            "this conversation belongs to another user"
        );
    }

    #[test]
    fn only_a_non_group_oidc_inbound_may_claim() {
        use kubeclaw_store::Verification as V;
        let group = kubeclaw_proto::channel::ConversationKind::Group as i32;
        assert!(may_claim(V::OidcJwt, 0));
        assert!(!may_claim(V::OidcJwt, group));
        for v in [
            V::None,
            V::AdapterAttested,
            V::MatrixEvent,
            V::SignedWebhook,
        ] {
            assert!(!may_claim(v, 0), "{v:?}");
        }
    }

    /// #154: UNSPECIFIED is GROUP for the DM gate (`dm_only`, `/secret`, link redemption) and
    /// not-GROUP for ownership claiming on `oidc_jwt`. Both are intended; this pins them together
    /// so neither changes alone. The proto and the adapter guide say the same.
    #[test]
    fn unspecified_is_group_for_the_dm_gate_and_not_group_for_ownership_claiming() {
        use super::device::conversation_is_direct;
        use kubeclaw_proto::channel::ConversationKind as K;
        use kubeclaw_store::Verification as V;
        let unspecified = K::Unspecified as i32;
        assert!(!conversation_is_direct(unspecified));
        assert!(may_claim(V::OidcJwt, unspecified));
        // An unknown future value behaves the same way.
        assert!(!conversation_is_direct(99));
        assert!(may_claim(V::OidcJwt, 99));
        // DIRECT passes both; GROUP fails both.
        assert!(conversation_is_direct(K::Direct as i32));
        assert!(may_claim(V::OidcJwt, K::Direct as i32));
        assert!(!conversation_is_direct(K::Group as i32));
        assert!(!may_claim(V::OidcJwt, K::Group as i32));
    }

    #[test]
    fn only_run_accepted_creates_conversations_and_it_goes_through_claim_or_load() {
        // Built from parts so this test's own source never matches.
        let needle = format!("{}{}", "load_or_create_conversation", "(");
        fn walk(dir: &std::path::Path, needle: &str, hits: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, needle, hits);
                    continue;
                }
                if p.extension().is_some_and(|x| x == "rs") {
                    // Production code only: a test module may seed a conversation directly.
                    let src = crate::source_scan::non_test_code(&std::fs::read_to_string(&p).unwrap());
                    for (n, l) in src.lines().enumerate() {
                        if l.contains(needle) && !l.trim_start().starts_with("//") {
                            hits.push(format!("{}:{}", p.display(), n + 1));
                        }
                    }
                }
            }
        }
        let mut hits = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &needle,
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "production code must create conversations only via claim_or_load: {hits:?}"
        );
    }
}

#[cfg(test)]
mod control_tests {
    use super::{
        approval_control_covered, cancel_covered, group_refused_now, origin_for_conversation_kind, refuse_for_group_policy,
        scrub_if_secret, scrub_secret_inbound, Admit, Control,
    };
    use kubeclaw_store::Verification;

    #[test]
    fn scrubbing_wipes_the_text_and_the_signed_body() {
        let mut i = kubeclaw_proto::channel::Inbound {
            text: "/secret acme sk-1".to_string(),
            signed_request: Some(kubeclaw_proto::channel::SignedRequest {
                body: b"{\"text\":\"/secret acme sk-1\"}".to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        };
        scrub_secret_inbound(&mut i);
        assert!(i.text.is_empty());
        assert!(i.signed_request.unwrap().body.is_empty());
    }

    /// The live Inbound is wiped after a consumed `/secret` (and only then): removing the scrub from `scrub_if_secret` fails this.
    #[test]
    fn the_live_inbound_is_scrubbed_after_a_secret_is_consumed_and_only_then() {
        let inbound = || kubeclaw_proto::channel::Inbound {
            text: "/secret acme sk-live-1".to_string(),
            signed_payload: b"/secret acme sk-live-1".to_vec(),
            signed_request: Some(kubeclaw_proto::channel::SignedRequest {
                body: b"{\"text\":\"/secret acme sk-live-1\"}".to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let attempt = crate::secrets::chat::SecretAttempt::new(
            crate::secrets::chat::parse_secret_command("/secret acme sk-live-1").unwrap(),
            kubeclaw_store::PrincipalId(uuid::Uuid::from_u128(1)),
            true,
            false,
            &inbound(),
            None,
        );
        let mut i = inbound();
        scrub_if_secret(&Admit::Secret(attempt), &mut i);
        assert!(i.text.is_empty() && i.signed_payload.is_empty());
        assert!(i.signed_request.unwrap().body.is_empty());
        // Control: an ordinary message is not touched (the model needs its text).
        let mut m = inbound();
        scrub_if_secret(&Admit::refuse("c", "m"), &mut m);
        assert_eq!(m.text, "/secret acme sk-live-1");
    }

    #[test]
    fn the_group_gate_table_over_scheme_policy_and_kind() {
        use kubeclaw_store::GroupPolicy;
        let schemes = [
            Verification::None,
            Verification::AdapterAttested,
            Verification::OidcJwt,
            Verification::MatrixEvent,
            Verification::SignedWebhook,
        ];
        for v in schemes {
            for policy in [GroupPolicy::DmOnly, GroupPolicy::Members] {
                for raw in [1, 2, 0, 7, -1, 99] {
                    let expected = v == Verification::AdapterAttested
                        && match policy {
                            GroupPolicy::DmOnly => raw != 1,
                            GroupPolicy::Members => raw != 1 && raw != 2,
                        };
                    assert_eq!(
                        refuse_for_group_policy(v, policy, raw),
                        expected,
                        "{v:?} {policy:?} {raw}"
                    );
                }
            }
        }
    }

    #[test]
    fn conversation_is_group_is_true_only_for_group() {
        use super::device::conversation_is_group;
        assert!(conversation_is_group(2));
        for raw in [0, 1, 7, -1, 99] {
            assert!(!conversation_is_group(raw), "{raw}");
        }
    }

    #[tokio::test]
    async fn the_dequeue_group_recheck_fails_closed_and_never_queries_for_direct() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        assert!(group_refused_now(&pool, "no-such-instance", 2).await);
        assert!(!group_refused_now(&pool, "no-such-instance", 1).await);
    }

    #[test]
    fn cancel_is_covered_on_none_adapter_attested_and_oidc_jwt_but_not_on_signed_event_schemes() {
        for v in [Verification::None, Verification::AdapterAttested, Verification::OidcJwt] {
            assert!(cancel_covered(v), "{v:?} honours CANCEL");
        }
        for v in [Verification::MatrixEvent, Verification::SignedWebhook] {
            assert!(!cancel_covered(v), "{v:?} must still refuse CANCEL before any verifier call");
        }
    }

    #[test]
    fn approval_controls_share_the_cancel_truth_table() {
        for v in [Verification::None, Verification::AdapterAttested, Verification::OidcJwt, Verification::MatrixEvent, Verification::SignedWebhook] {
            assert_eq!(approval_control_covered(v), cancel_covered(v), "{v:?}");
        }
    }

    #[test]
    fn control_values_parse_and_an_unknown_one_is_an_error_not_none() {
        assert_eq!(Control::try_from(0), Ok(Control::None));
        assert_eq!(Control::try_from(1), Ok(Control::Cancel));
        assert_eq!(Control::try_from(2), Ok(Control::Approve));
        assert_eq!(Control::try_from(3), Ok(Control::Deny));
        assert!(Control::try_from(4).is_err());
        assert!(Control::try_from(7).is_err());
        assert!(Control::try_from(-1).is_err());
    }

    #[test]
    fn only_a_declared_direct_conversation_makes_a_direct_turn() {
        use kubeclaw_proto::channel::ConversationKind as K;
        assert!(origin_for_conversation_kind(K::Direct as i32).direct);
        for raw in [K::Group as i32, 0, 99, -1] {
            assert!(
                !origin_for_conversation_kind(raw).direct,
                "kind {raw} must not be DIRECT (fail closed)"
            );
        }
    }
}

#[cfg(test)]
mod registered_tests {
    use super::*;

    #[test]
    fn registered_echoes_features_and_reports_the_constant_limits() {
        let features = kubeclaw_proto::channel::Features {
            streaming: true,
            max_message_bytes: 7,
            ..Default::default()
        };
        let msg = build_registered(
            "i1",
            "oidc_jwt",
            features,
            &serde_json::json!({"a": 1}),
            crate::blob::MAX_ATTACHMENT_BYTES,
        );
        let Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(r)) = msg.payload
        else {
            panic!("expected Registered");
        };
        assert_eq!(r.instance_id, "i1");
        assert_eq!(r.verification, "oidc_jwt");
        assert_eq!(r.effective_features, Some(features));
        let l = r.limits.unwrap();
        assert_eq!(
            l.max_attachment_bytes as usize,
            crate::blob::MAX_ATTACHMENT_BYTES
        );
        let tier_on = build_registered("i1", "oidc_jwt", features, &serde_json::json!({}), 8 * 1024 * 1024);
        let Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(r8)) = tier_on.payload else {
            panic!("expected Registered");
        };
        assert_eq!(r8.limits.unwrap().max_attachment_bytes, 8_388_608, "the advertised limit is the effective ceiling");
        assert_eq!(
            l.outbound_buffer_frames as usize,
            registry::MAX_PENDING_PER_INSTANCE
        );
        assert_eq!(r.config_json, r#"{"a":1}"#);
        assert_eq!(r.server_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(l.max_inbound_text_bytes, 262_144);
        assert_eq!(l.max_conversation_ref_bytes, 512);
    }

    #[test]
    fn registered_echoes_tool_events() {
        for declared in [false, true] {
            let features = kubeclaw_proto::channel::Features { tool_events: declared, ..Default::default() };
            let msg = build_registered("i1", "oidc_jwt", features, &serde_json::json!({}), 1);
            let Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(r)) = msg.payload else {
                panic!("expected Registered");
            };
            assert_eq!(r.effective_features.unwrap().tool_events, declared);
        }
    }

    #[test]
    fn registered_echoes_retractions() {
        for declared in [false, true] {
            let features = kubeclaw_proto::channel::Features { retractions: declared, ..Default::default() };
            let msg = build_registered("i1", "oidc_jwt", features, &serde_json::json!({}), 1);
            let Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(r)) = msg.payload else {
                panic!("expected Registered");
            };
            assert_eq!(r.effective_features.unwrap().retractions, declared);
        }
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn stream_errors_map_to_fixed_statuses_or_nothing() {
        use tonic::{Code, Status};
        let over = forwardable_stream_error(&Status::out_of_range(
            "Error, decoded message length too large: found 9 bytes, the limit is: 4 bytes",
        ))
        .expect("forwarded");
        assert_eq!(over.code(), Code::OutOfRange);
        assert_eq!(
            over.message(),
            "inbound frame is over the 1048576 byte (1 MiB) limit"
        );
        // The real prost text, taken from an actual decode failure.
        let real = {
            use kubeclaw_proto::prost::Message;
            kubeclaw_proto::channel::ChannelMsg::decode(&[0x0a, 0x05, 0x01][..])
                .unwrap_err()
                .to_string()
        };
        let bad = forwardable_stream_error(&Status::internal(real)).expect("forwarded");
        assert_eq!(bad.code(), Code::InvalidArgument);
        assert_eq!(bad.message(), "malformed inbound frame");
        for other in [
            Status::internal("h2 protocol error: stream reset"),
            Status::cancelled("client cancelled"),
            Status::unavailable("transport error"),
            Status::unknown("x"),
        ] {
            assert!(forwardable_stream_error(&other).is_none(), "{other:?}");
        }
    }

    #[test]
    fn text_is_limited_in_bytes_at_the_boundary() {
        assert!(check_inbound_text("").is_ok());
        assert!(check_inbound_text(&"a".repeat(262_144)).is_ok());
        assert!(check_inbound_text(&"a".repeat(262_145)).is_err());
        // 131073 two-byte characters: few characters, 262146 bytes.
        assert!(check_inbound_text(&"\u{e9}".repeat(131_072)).is_ok());
        assert!(check_inbound_text(&"\u{e9}".repeat(131_073)).is_err());
    }

    #[test]
    fn conversation_ref_must_be_1_to_512_bytes_without_nul() {
        assert!(check_conversation_ref("").is_err());
        assert!(check_conversation_ref("a").is_ok());
        assert!(check_conversation_ref(&"a".repeat(512)).is_ok());
        assert!(check_conversation_ref(&"a".repeat(513)).is_err());
        assert!(check_conversation_ref("a\0b").is_err());
        // Bytes, not characters: 257 two-byte characters is 514 bytes.
        assert!(check_conversation_ref(&"\u{e9}".repeat(256)).is_ok());
        assert!(check_conversation_ref(&"\u{e9}".repeat(257)).is_err());
    }

    #[test]
    fn native_identity_is_bounded_on_weak_schemes_only_and_empty_is_untouched() {
        use kubeclaw_store::Verification as V;
        for weak in [V::None, V::AdapterAttested] {
            assert!(check_native_identity(weak, "").is_ok());
            assert!(check_native_identity(weak, "alice").is_ok());
            assert!(check_native_identity(weak, &"a".repeat(256)).is_ok());
            assert!(check_native_identity(weak, &"a".repeat(257)).is_err());
            // Characters, not bytes: 256 two-byte characters is fine.
            assert!(check_native_identity(weak, &"\u{e9}".repeat(256)).is_ok());
            assert!(check_native_identity(weak, "a\nb").is_err());
            assert!(check_native_identity(weak, "a\0b").is_err());
        }
        for other in [V::OidcJwt, V::MatrixEvent, V::SignedWebhook] {
            assert!(check_native_identity(other, &"a".repeat(1000)).is_ok());
            assert!(check_native_identity(other, "a\nb").is_ok());
            assert!(check_native_identity(other, "").is_ok());
        }
    }

    #[test]
    fn a_cancel_is_not_text_limited_but_is_ref_limited() {
        let mut i = Inbound {
            conversation_ref: "c".into(),
            text: "a".repeat(262_145),
            ..Default::default()
        };
        assert!(matches!(
            limit_refusal(&i, Control::None),
            Some(Admit::Refuse { code: MESSAGE_TOO_LARGE_CODE, .. })
        ));
        assert!(limit_refusal(&i, Control::Cancel).is_none());
        i.conversation_ref = String::new();
        assert!(matches!(
            limit_refusal(&i, Control::Cancel),
            Some(Admit::Refuse { code: INVALID_CONVERSATION_REF_CODE, .. })
        ));
    }
}

#[cfg(test)]
mod verify_error_tests {
    use super::*;
    use crate::auth::signed_webhook::SignedWebhookReject as R;
    use crate::auth::{MatrixVerifyError as M, OidcVerifyError as O};

    #[test]
    fn each_class_maps_to_its_decision_18_code() {
        assert_eq!(VerifyError::Expired.code(), "identity_expired");
        assert_eq!(VerifyError::Invalid("x").code(), "identity_invalid");
        assert_eq!(VerifyError::Unavailable.code(), "identity_unavailable");
        assert_eq!(
            VerifyError::Unavailable.message(),
            "identity verification is temporarily unavailable; try again later"
        );
    }

    #[test]
    fn oidc_errors_keep_expired_distinct_from_invalid_and_unavailable() {
        assert_eq!(
            VerifyError::from(O::Expired("e".into())),
            VerifyError::Expired
        );
        assert_eq!(
            VerifyError::from(O::Invalid("e".into())).code(),
            IDENTITY_INVALID_CODE
        );
        assert_eq!(
            VerifyError::from(O::Unavailable("e".into())),
            VerifyError::Unavailable
        );
    }

    #[test]
    fn matrix_errors_map_by_who_is_at_fault() {
        assert_eq!(
            VerifyError::from(M::Invalid("e".into())).code(),
            IDENTITY_INVALID_CODE
        );
        assert_eq!(
            VerifyError::from(M::Unavailable("e".into())),
            VerifyError::Unavailable
        );
    }

    #[test]
    fn signed_webhook_operator_side_rejects_are_unavailable_the_rest_invalid() {
        for r in [
            R::ConfigInvalid("x".into()),
            R::BrokerVerifyFailed("x".into()),
        ] {
            assert_eq!(VerifyError::from(&r), VerifyError::Unavailable, "{r:?}");
        }
        for r in [
            R::SignatureInvalid,
            R::Skew,
            R::NotJson,
            R::ConversationMismatch,
        ] {
            assert_eq!(VerifyError::from(&r).code(), IDENTITY_INVALID_CODE, "{r:?}");
        }
    }

    #[test]
    fn no_identity_wire_message_mentions_account_status() {
        for e in [
            VerifyError::Expired,
            VerifyError::Invalid(IDENTITY_INVALID_MESSAGE),
            VerifyError::Unavailable,
        ] {
            assert!(!e.message().to_lowercase().contains("disabled"));
        }
    }
}

#[cfg(test)]
mod storable_native_identity_tests {
    use super::{storable_native_identity, storable_native_message_id};

    #[test]
    fn storable_native_message_id_accepts_a_valid_id_and_bounds_the_rest() {
        assert_eq!(storable_native_message_id("m-1".into()).as_deref(), Some("m-1"));
        assert_eq!(storable_native_message_id("x".repeat(256)).map(|s| s.len()), Some(256), "256 bytes is the boundary");
        assert_eq!(storable_native_message_id("x".repeat(257)), None);
        assert_eq!(storable_native_message_id(String::new()), None, "empty = not provided");
        assert_eq!(storable_native_message_id("a\0b".into()), None, "a NUL would fail the INSERT");
        // the bound is BYTES: a euro sign is 3 bytes
        assert!(storable_native_message_id("€".repeat(85)).is_some());
        assert_eq!(storable_native_message_id("€".repeat(86)), None);
    }

    #[test]
    fn only_a_bounded_control_free_identity_is_stored() {
        assert_eq!(
            storable_native_identity("alice".into()).as_deref(),
            Some("alice")
        );
        assert_eq!(
            storable_native_identity("a".repeat(256)).map(|s| s.len()),
            Some(256)
        );
        assert_eq!(storable_native_identity(String::new()), None);
        assert_eq!(storable_native_identity("a".repeat(257)), None);
        assert_eq!(storable_native_identity("a\nb".into()), None);
    }
}

#[cfg(test)]
mod durable_payload_tests {
    use super::*;

    /// T3: every data field of `Accepted` survives the JSON payload and back, with the admitting credential.
    #[test]
    fn accepted_round_trips_through_its_durable_payload() {
        let principal = kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
        let m = Accepted {
            owner: Owner::new(principal, "stranger"),
            principal,
            idem: Some("scoped-key".into()),
            text: "hello".into(),
            attachments: vec![AttachmentRef { uri: "blob:sha256:ab".into(), mime: "text/plain".into(), size: 9, sha256: "ab".into(), name: "a.txt".into() }],
            weak_sender: Some("native".into()),
            direct: true,
            native_identity: "stranger".into(),
            conversation_kind: 2,
            native_message_id: "m-1".into(),
            claim: true,
        };
        let json = serde_json::to_value(m.to_payload("hash-1")).unwrap();
        let payload: crate::turn::durable::InboundTurnPayload = serde_json::from_value(json).unwrap();
        let (back, hash) = Accepted::from_payload(payload);
        assert_eq!(hash, "hash-1");
        assert_eq!(back.owner, m.owner);
        assert_eq!(back.owner.parts().1, Some("stranger"), "an anonymous owner keeps its subject");
        assert_eq!(
            (back.principal, back.idem, back.text, back.attachments, back.weak_sender),
            (m.principal, m.idem, m.text, m.attachments, m.weak_sender)
        );
        assert_eq!(
            (back.direct, back.native_identity, back.conversation_kind, back.native_message_id, back.claim),
            (m.direct, m.native_identity, m.conversation_kind, m.native_message_id, m.claim)
        );
    }
}

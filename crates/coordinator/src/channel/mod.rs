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
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.registry.disconnect(&self.instance_id, &self.token);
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
    let (instance_id, cancel, verified_hash) = match inbound.next().await {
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
            let token = registry.attach(
                register.instance_id.clone(),
                register.features.unwrap_or_default(),
                tx.clone(),
                verified_hash.clone(),
            );
            (register.instance_id, token, verified_hash)
        }
        _ => return, // non-conforming first frame: nothing to attach, connection dropped
    };

    let _session_guard = SessionGuard {
        registry: registry.clone(),
        instance_id: instance_id.clone(),
        token: cancel.clone(),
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
                        if let Some(ChannelPayload::Inbound(inbound_msg)) = msg.payload {
                            // Each Inbound runs its own turn concurrently --
                            // this loop's only job is reading the next frame
                            // off the wire, never blocking on one turn's
                            // completion before the next Inbound (possibly
                            // for a different conversation) can start.
                            tokio::spawn(handle_inbound(
                                registry.clone(),
                                deps.clone(),
                                sink.clone(),
                                instance_id.clone(),
                                inbound_msg,
                            ));
                        }
                        // Ack/Error: read and discarded, matching Task 1's
                        // original scope.
                    }
                    _ => break, // stream error or clean EOF from the peer
                }
            }
        }
    }
    // `_session_guard` disconnects this session on drop (token-aware: it
    // only clears the sender if this session is still the attached one).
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
                .send_end(
                    &turn_id,
                    "",
                    Some("internal error".to_string()),
                    crate::turn::OutboundRich::default(),
                )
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
    // Architecture spec §7 step 2 / M2c spec §2, superseded by M2d spec
    // §3-§4 (risk 13): the channel's manifest declares an explicit
    // `verification` scheme (`none` | `oidc_jwt` | `matrix_event`) instead
    // of a `verified_identity` boolean, and the coordinator dispatches on
    // that scheme directly -- it never infers a scheme from whether a
    // `signed_payload` happens to be present. Previously a presented
    // signed_payload was always run through OIDC verification, even on a
    // channel that didn't require it, on the theory that a deliberately
    // broken token was a signal worth rejecting for; that binding rule is
    // now expressed per-scheme instead: a `none` channel has no scheme to
    // check a payload against at all, so it rejects outright rather than
    // guessing `oidc_jwt`.
    //
    // This retired M2a's fail-closed placeholder guard, which refused every
    // turn on a verified_identity=true channel outright because no
    // verification existed at all. See git history for that guard's own
    // comment; `verify_and_resolve_oidc_principal` below is the
    // verification it was standing in for.
    let verification = match kubeclaw_store::channel_verification(&deps.pool, &instance_id).await {
        Ok(v) => v,
        Err(e) => {
            // Fail closed here too: if we cannot determine this channel's
            // verification scheme, we must not assume it is `none`.
            tracing::error!(
                error = %e,
                instance_id = %instance_id,
                "could not determine this channel's verification scheme; \
                 refusing the turn rather than assuming it does not require one"
            );
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "this channel requires verified identity, which is not available",
            );
            return;
        }
    };

    let mut signed_webhook_ctx: Option<crate::auth::signed_webhook::VerifiedSignedWebhook> = None;
    let principal = match verification {
        kubeclaw_store::Verification::None => {
            if !inbound.signed_payload.is_empty() {
                // Never guess a scheme (M2d spec §4): a payload presented on
                // a `none` channel is rejected outright rather than run
                // through OIDC verification on spec.
                tracing::error!(
                    instance_id = %instance_id,
                    "rejecting turn: a signed_payload was presented on a channel with no \
                     verification scheme"
                );
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    "this channel does not accept signed payloads",
                );
                return;
            }
            let provider = format!("channel:{instance_id}");
            match kubeclaw_store::resolve_principal(&deps.pool, &provider, &inbound.native_identity)
                .await
            {
                Ok(Some(p)) => p,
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
                    reject(
                        &registry,
                        &instance_id,
                        &turn_id,
                        "looking up identity failed",
                    );
                    return;
                }
            }
        }
        kubeclaw_store::Verification::OidcJwt => {
            match verify_and_resolve_oidc_principal(&deps, &inbound.signed_payload).await {
                Ok(p) => p,
                Err(e) => {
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
                    reject(
                        &registry,
                        &instance_id,
                        &turn_id,
                        "this channel requires verified identity, which is not available",
                    );
                    return;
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
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    "this channel requires verified identity, which is not available",
                );
                return;
            }
            let event_id = match std::str::from_utf8(&inbound.signed_payload) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        instance_id = %instance_id,
                        "rejecting turn: matrix signed_payload is not valid UTF-8"
                    );
                    reject(
                        &registry,
                        &instance_id,
                        &turn_id,
                        "this channel requires verified identity, which is not available",
                    );
                    return;
                }
            };
            let Some(verifier) = deps.matrix.as_deref() else {
                tracing::error!(
                    instance_id = %instance_id,
                    "rejecting turn: no Matrix verifier is configured for this coordinator"
                );
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    "this channel requires verified identity, which is not available",
                );
                return;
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
                reject(&registry, &instance_id, &turn_id, "verification failed");
                return;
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
                    reject(
                        &registry,
                        &instance_id,
                        &turn_id,
                        "looking up identity failed",
                    );
                    return;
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
            match crate::auth::signed_webhook::verify_signed_webhook(&deps, &instance_id, &inbound)
                .await
            {
                Ok(v) => {
                    let p = v.principal;
                    signed_webhook_ctx = Some(v);
                    p
                }
                Err(reject_reason) => {
                    tracing::error!(
                        reason = reject_reason.reason(),
                        instance_id = %instance_id,
                        "rejecting turn: signed_webhook verification failed"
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
        }
    };

    // M2d spec §3-§4 (M7): dedupe only after verification has succeeded --
    // never before, so a rejected/forged delivery can never burn a real
    // key (every failure path above already `return`ed). `dedupe_key`
    // returning `Ok(None)` (a non-matrix channel with no idempotency_key)
    // means there is nothing to gate on at all: preserves current
    // behaviour for adapters that never send one, rather than treating an
    // empty string as a real, collidable key. `Err` (fix round 1: an
    // unreadable `matrix_event` signed_payload) fails closed -- reject,
    // same as every other verification failure above, never let it
    // through ungated.
    //
    // Fix round 1 (quality review, Critical): what happens between here and
    // the turn starting matters just as much as the gate itself --
    // `dedupe_key_for_release` stays in scope past this block precisely so
    // the conversation-load failure path below can undo the insert.
    //   (a) pre-turn failure (e.g. `load_or_create_conversation` errors,
    //       below): the key is released. Nothing observable happened for
    //       this delivery -- no reply was sent, no tool ran -- so a future
    //       redelivery of the same key must be free to try again.
    //   (b) the turn has started (`sink.bind_turn`/`run_turn`, further
    //       below), even if it then errors: the key is never released. By
    //       then tools may already have executed and the caller has
    //       already received a reply (a normal result or `run_turn`'s own
    //       generic error) -- that delivery is handled, permanently, and
    //       an automatic redelivery must not replay it and risk
    //       double-executing those side effects. Resending requires a new
    //       message (a new dedupe key), not a bare retry.
    //   (c) the residual gap: a coordinator crash strictly between the
    //       `mark_inbound_seen` insert and the turn actually starting
    //       (before `sink.bind_turn`) leaves the key burned with nothing
    //       ever having run for it -- a redelivery in that exact window is
    //       dropped forever. Accepted risk: no observable action was lost
    //       (nothing ran), only the chance to retry automatically: an
    //       operator/adapter-level resend with a new idempotency_key still
    //       recovers it.
    let dedupe_key_for_release = match dedupe_key(
        verification,
        &inbound,
        signed_webhook_ctx.as_ref(),
    ) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(error = %e, instance_id = %instance_id, "computing the inbound dedupe key failed");
            reject(
                &registry,
                &instance_id,
                &turn_id,
                "this channel requires verified identity, which is not available",
            );
            return;
        }
    };
    if let Some(key) = &dedupe_key_for_release {
        match kubeclaw_store::inbound::mark_inbound_seen(&deps.pool, &instance_id, key).await {
            Ok(true) => {}
            Ok(false) => {
                // Ack by doing nothing further: no reject, no turn. The
                // adapter already got (or will get, on its own retry/redelivery
                // logic) whatever ack it needs from the transport layer --
                // this is not that ack, it is simply "there is nothing left
                // to do for this frame".
                tracing::debug!(
                    instance_id = %instance_id,
                    dedupe_key = %key,
                    "dropping duplicate inbound delivery"
                );
                return;
            }
            Err(e) => {
                // Fail closed: an inbound we cannot prove is new must not
                // start a turn, exactly like every other failure path in
                // this function. Detail to the log, a generic message on
                // the wire (same rule as the identity/conversation errors
                // below).
                tracing::error!(error = %e, instance_id = %instance_id, "inbound dedupe check failed");
                reject(
                    &registry,
                    &instance_id,
                    &turn_id,
                    "checking inbound deduplication failed",
                );
                return;
            }
        }
    }

    let conversation = match kubeclaw_store::conversation::load_or_create_conversation(
        &deps.pool,
        &instance_id,
        &inbound.conversation_ref,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            // (a) pre-turn failure: release the key (fix round 1) so a
            // legitimate redelivery isn't permanently dropped -- nothing
            // observable happened yet for this delivery. If the release
            // itself fails, log it (never mask the original error) and
            // still reject: the delivery is refused either way, the log
            // line is what tells an operator the key may now be stuck.
            if let Some(key) = &dedupe_key_for_release {
                if let Err(release_err) =
                    kubeclaw_store::inbound::release_inbound_seen(&deps.pool, &instance_id, key)
                        .await
                {
                    tracing::error!(
                        error = %release_err,
                        instance_id = %instance_id,
                        dedupe_key = %key,
                        "releasing the inbound dedupe key after a pre-turn failure also failed"
                    );
                }
            }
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
    //
    // (b) from this line on, the dedupe key (if any) is never released,
    // even if `run_turn` below returns an error -- see the case (a)/(b)/(c)
    // comment above the dedupe gate. A turn that has started may already
    // have run tools or delivered a reply (including `run_turn`'s own
    // generic error reply); an automatic redelivery must not replay it.
    sink.bind_turn(&turn_id, &instance_id);
    bound.store(true, Ordering::SeqCst);
    let ctx = TurnContext {
        conversation,
        principal,
        channel_instance: instance_id,
        conversation_ref: inbound.conversation_ref,
        turn_id: TurnId(turn_id),
    };
    // V7: for signed_webhook, the message text is always the VERIFIED
    // body's `text_pointer` value -- the adapter's own `Inbound.text` is
    // ignored, so a compromised adapter cannot pair genuinely-signed
    // identity with forged text. Every other scheme keeps using the
    // adapter's claim, unchanged.
    let text = signed_webhook_ctx
        .as_ref()
        .map(|c| c.text.clone())
        .unwrap_or(inbound.text);
    if let Err(e) = run_turn(&deps, ctx, Some(text), inbound.attachments).await {
        // `run_turn` itself only ever returns Err if `send_end` (its own
        // terminal step) failed to send -- the turn's own outcome, success
        // or failure, was already delivered before this point.
        tracing::error!(error = %e, "run_turn's own terminal delivery failed");
    }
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
    signed_payload: &[u8],
) -> anyhow::Result<kubeclaw_store::PrincipalId> {
    if signed_payload.is_empty() {
        anyhow::bail!("no signed_payload was presented");
    }
    let verifier = deps
        .oidc
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no OIDC verifier is configured for this coordinator"))?;
    let token = std::str::from_utf8(signed_payload)
        .map_err(|e| anyhow::anyhow!("signed_payload is not valid UTF-8: {e}"))?;
    let claims = verifier.verify(token).await?;

    // Field names deliberately align (`auth::oidc::OidcClaims`'s doc
    // comment) -- claims feed straight into `VerifiedOidcIdentity`, never
    // wire fields: `principal` is derived entirely from what the token
    // proved, not from anything the client sent alongside it.
    let identity = kubeclaw_store::identity::VerifiedOidcIdentity {
        issuer: claims.issuer.clone(),
        subject: claims.subject,
        email: claims.email,
    };
    let principal = kubeclaw_store::identity::resolve_or_provision_oidc(&deps.pool, &identity)
        .await
        .map_err(|e| anyhow::anyhow!("resolving/provisioning the verified OIDC subject: {e}"))?;

    // S3-T4: refuse a disabled account here too, not only via
    // `run_turn_body`'s own chokepoint check -- the caller (`handle_inbound_
    // body`) maps any `Err` from this function to the same generic
    // "verified identity ... not available" rejection every other
    // verification failure on this path uses, so this never reaches the
    // model either way, but failing here is cheaper (skips the group
    // reconciliation write below for an account that cannot act anyway).
    let active: Option<bool> =
        sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1"#)
            .bind(principal.0)
            .fetch_optional(&deps.pool)
            .await?;
    if active != Some(true) {
        anyhow::bail!("resolved principal is disabled");
    }

    // Reconciled against the verified issuer, never a wire field -- a claim
    // can only ever touch memberships sourced from that same issuer (spec
    // §4), so it cannot reach another issuer's or an administrator's grants.
    kubeclaw_store::identity::reconcile_groups(
        &deps.pool,
        principal,
        &claims.issuer,
        &claims.groups,
    )
    .await
    .map_err(|e| anyhow::anyhow!("reconciling groups for the verified OIDC subject: {e}"))?;

    Ok(principal)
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
/// For every other scheme, `Ok` of the adapter's own `idempotency_key` --
/// except when it's empty, which is `Ok(None)`, not `Ok(Some(""))`: an
/// empty string is not a real key, and every adapter that has never sent
/// one must keep behaving exactly as it did before M7 (no dedupe at all),
/// not have every one of its deliveries collide on the same empty-string
/// row.
fn dedupe_key(
    verification: kubeclaw_store::Verification,
    inbound: &Inbound,
    signed_webhook: Option<&crate::auth::signed_webhook::VerifiedSignedWebhook>,
) -> anyhow::Result<Option<String>> {
    match verification {
        kubeclaw_store::Verification::MatrixEvent => std::str::from_utf8(&inbound.signed_payload)
            .map(|s| Some(s.to_string()))
            .map_err(|e| anyhow::anyhow!("verified matrix event_id is not valid UTF-8: {e}")),
        kubeclaw_store::Verification::None | kubeclaw_store::Verification::OidcJwt => {
            if inbound.idempotency_key.is_empty() {
                Ok(None)
            } else {
                Ok(Some(inbound.idempotency_key.clone()))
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
            hasher.update(ctx.signature.as_bytes());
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
pub async fn run_inbound_pruner(pool: sqlx::PgPool) {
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
                tracing::debug!(pruned, "inbound_seen prune tick");
            }
            Ok(Err(e)) => tracing::error!(error = %e, "prune_inbound_seen failed"),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in inbound_seen prune tick -- recovered, pruner continuing to the next tick"
            ),
        }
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
            ..Default::default()
        },
    );
}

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
        }
    }

    #[test]
    fn none_scheme_uses_the_idempotency_key_when_present() {
        assert_eq!(
            dedupe_key(Verification::None, &inbound("k1", &[]), None).unwrap(),
            Some("k1".to_string())
        );
    }

    #[test]
    fn none_scheme_with_an_empty_idempotency_key_is_no_dedupe() {
        assert_eq!(
            dedupe_key(Verification::None, &inbound("", &[]), None).unwrap(),
            None
        );
    }

    #[test]
    fn oidc_jwt_scheme_uses_the_idempotency_key_when_present() {
        assert_eq!(
            dedupe_key(Verification::OidcJwt, &inbound("k2", &[]), None).unwrap(),
            Some("k2".to_string())
        );
    }

    #[test]
    fn oidc_jwt_scheme_with_an_empty_idempotency_key_is_no_dedupe() {
        assert_eq!(
            dedupe_key(Verification::OidcJwt, &inbound("", &[]), None).unwrap(),
            None
        );
    }

    #[test]
    fn matrix_event_scheme_uses_the_signed_payload_as_utf8_ignoring_idempotency_key() {
        assert_eq!(
            dedupe_key(
                Verification::MatrixEvent,
                &inbound("adapter-sent-this-ignored", b"$event-id-123"),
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
            Some(&ctx),
        )
        .unwrap();
        let key2 = dedupe_key(
            Verification::SignedWebhook,
            &inbound("different-claim", &[]),
            Some(&ctx),
        )
        .unwrap();
        assert_eq!(
            key1, key2,
            "the dedupe key must depend only on credential+signature, not idempotency_key"
        );
        assert!(key1.is_some());
    }

    #[test]
    fn signed_webhook_scheme_with_no_context_is_an_error_not_a_silent_none() {
        // Fail-closed positive control: dedupe_key must never silently skip
        // dedupe for signed_webhook just because the caller forgot to pass
        // the verified context.
        assert!(dedupe_key(Verification::SignedWebhook, &inbound("k", &[]), None).is_err());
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
            let token = r2.attach("chan-1".to_string(), Features::default(), tx, "h".into());
            let _guard = SessionGuard {
                registry: r2.clone(),
                instance_id: "chan-1".to_string(),
                token,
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

    /// The session future being dropped mid-await (aborted task) also cleans up.
    #[tokio::test]
    async fn dropping_the_session_future_disconnects_the_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(4);
        let r2 = registry.clone();
        let handle = tokio::spawn(async move {
            let token = r2.attach("chan-1".to_string(), Features::default(), tx, "h".into());
            let _guard = SessionGuard {
                registry: r2.clone(),
                instance_id: "chan-1".to_string(),
                token,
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

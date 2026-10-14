//! A fake coordinator that drives a channel adapter through the §6.1 gRPC
//! protocol and reports whether the adapter conforms.
//!
//! This is the *only* coordinator-side component in Milestone 1 (spec §11):
//! no agent loop, no LLM client, no turn semantics. It answers exactly one
//! question — does this adapter speak the wire protocol correctly? — and
//! answers it against a real counterpart process, not a mock of one.

use std::{
    collections::HashSet,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload,
    channel_service_client::ChannelServiceClient,
    channel_service_server::{ChannelService, ChannelServiceServer},
    coordinator_msg::Payload as CoordinatorPayload,
    AttachmentRef, ChannelMsg, Control, CoordinatorMsg, Error as WireError, Features, Inbound,
    Link, OutboundChunk, OutboundEnd, OutboundStart,
};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tonic::{transport::Server, Request, Response, Status, Streaming};

/// A single named check that failed, with enough detail for a third-party
/// adapter author to know what they got wrong. Never a bare assert — the
/// harness's entire value is in this message.
#[derive(Debug, Clone)]
pub struct Finding {
    pub check: String,
    pub detail: String,
}

/// The result of a full conformance run: every check that ran and passed,
/// and every check that either failed or could not be decided (timeouts
/// count as failures — see `run_channel_suite`).
#[derive(Debug, Clone, Default)]
pub struct ConformanceReport {
    pub passed: Vec<String>,
    pub failed: Vec<Finding>,
    /// OPTIONAL advisories (G7): they never make an adapter non-conformant.
    pub warnings: Vec<Finding>,
}

impl ConformanceReport {
    fn pass(&mut self, check: &str) {
        // A check may be evaluated more than once across a session (e.g. once
        // per Inbound). Only record it as passed if nothing has already
        // failed it; a later pass never erases an earlier, real failure.
        if !self.failed.iter().any(|f| f.check == check) && !self.passed.iter().any(|p| p == check)
        {
            self.passed.push(check.to_string());
        }
    }

    fn warn(&mut self, check: &str, detail: impl Into<String>) {
        self.warnings.push(Finding {
            check: check.to_string(),
            detail: detail.into(),
        });
    }

    fn fail(&mut self, check: &str, detail: impl Into<String>) {
        self.passed.retain(|p| p != check);
        self.failed.push(Finding {
            check: check.to_string(),
            detail: detail.into(),
        });
    }
}

// Public so external tests (e.g. tests/nonconforming_stub.rs) can assert
// against a specific check name instead of duplicating these strings.
pub const REGISTER_FIRST: &str = "register_first";
pub const NATIVE_IDENTITY: &str = "native_identity_unnamespaced";
/// NOTE: as recorded by this harness, this check only proves the harness's
/// own reply could still be sent on the gRPC stream -- it is not proof the
/// adapter rendered anything correctly. See the long comment at its one call
/// site in `handle_inbound` for why, and
/// `conformance/channel/tests/reference_adapter.rs` for where the real
/// rendering proof (against a concrete adapter's own surface) lives.
pub const FEATURE_NEGOTIATION: &str = "feature_negotiation_honoured";
pub const IDEMPOTENCY_DEDUP: &str = "idempotency_dedup";
pub const RECONNECT_AFTER_DROP: &str = "reconnect_after_drop";
pub const MAX_MESSAGE_BYTES: &str = "max_message_bytes_respected";
pub const MISSING_CREDENTIAL_REJECTED: &str = "missing_credential_rejected";
/// PASSIVE, like `FEATURE_NEGOTIATION`: these two only prove the adapter
/// SURVIVED a reply whose `OutboundEnd` carried an attachment / consulted link
/// (the harness could still deliver it, R12). They do NOT prove the adapter
/// rendered either; that proof is yours, see `tests/reference_adapter.rs`.
pub const ATTACHMENTS_NEGOTIATION: &str = "attachments_feature_honoured";
pub const CONSULTED_LINKS_NEGOTIATION: &str = "consulted_links_feature_honoured";

/// OPTIONAL (not in `ALL_CHECKS`): decided only if the adapter sends a control `Inbound`. An adapter
/// without cancel support is conformant; one that sends a CANCEL must send it well-formed
/// (`control = CONTROL_CANCEL`, no attachments). The harness answers like a coordinator with
/// nothing to cancel (Start, then an `OutboundEnd` error `nothing_to_cancel`).
pub const CANCEL_CONTROL: &str = "cancel_control_wellformed";

/// Pure, so its own unit test pins the rule.
pub fn cancel_is_wellformed(inb: &Inbound) -> bool {
    inb.control == Control::Cancel as i32 && inb.attachments.is_empty()
}

/// The SHA-256 the harness's fixture attachment names. Not a real blob (the
/// harness has no blob server): it exists so a reference test can see the
/// adapter render exactly what the harness sent.
pub const HARNESS_ATTACHMENT_SHA256: &str =
    "abababababababababababababababababababababababababababababababab";

/// The extras the harness puts on a reply's `OutboundEnd`: ONLY what the
/// adapter declared at `Register` (a conformant coordinator never sends an
/// undeclared extra), pure so its own unit test pins that.
pub fn rich_extras_for(f: &Features) -> (Vec<AttachmentRef>, Vec<Link>) {
    let attachments = if f.attachments {
        vec![AttachmentRef {
            uri: format!("blob:sha256:{HARNESS_ATTACHMENT_SHA256}"),
            mime: "image/png".to_string(),
            size: 12,
            sha256: HARNESS_ATTACHMENT_SHA256.to_string(),
        }]
    } else {
        vec![]
    };
    let links = if f.consulted_links {
        vec![Link {
            uri: "https://example.com/source".to_string(),
            title: "Example source".to_string(),
        }]
    } else {
        vec![]
    };
    (attachments, links)
}

/// OPTIONAL G7 advisories (not in `ALL_CHECKS`): they warn, never fail.
pub const NATIVE_IDENTITY_STABLE: &str = "native_identity_is_stable_account_id";
pub const ATTESTED_FINGERPRINT: &str = "attested_fingerprint_present";
pub const CONVERSATION_KIND_SET: &str = "conversation_kind_set";

/// What the session observed on non-control Inbounds, for the G7 advisories.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct G7Evidence {
    pub inbounds: u32,
    pub phone_like: u32,
    pub with_fingerprint: u32,
    pub kind_unspecified: u32,
}

/// E.164-ish: an optional `+`, then 7 to 15 digits with at most spaces, dashes and parentheses between them, and nothing else. A BARE
/// digit string (no `+`, no separator) is NOT flagged: numeric account ids of that length (Telegram-style) are legitimate and stable.
pub fn looks_like_phone_number(id: &str) -> bool {
    let t = id.trim();
    if !t.starts_with('+') && t.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let body = t.strip_prefix('+').unwrap_or(t);
    if body.is_empty()
        || !body
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '(' | ')'))
    {
        return false;
    }
    (7..=15).contains(&body.chars().filter(char::is_ascii_digit).count())
}

/// Pure verdicts: (passed checks, warnings), each in the order identity, fingerprint, kind. No evidence decides nothing.
pub fn g7_verdicts(e: &G7Evidence) -> (Vec<&'static str>, Vec<(&'static str, String)>) {
    let mut passed = Vec::new();
    let mut warns = Vec::new();
    if e.inbounds == 0 {
        return (passed, warns);
    }
    if e.phone_like == 0 {
        passed.push(NATIVE_IDENTITY_STABLE);
    } else {
        warns.push((
            NATIVE_IDENTITY_STABLE,
            format!(
                "{} of {} Inbound(s) carried a phone-number-shaped native_identity; send a stable account id, never a phone number \
                 (docs/channel-adapter-guide.md section 13, item 1)",
                e.phone_like, e.inbounds
            ),
        ));
    }
    if e.with_fingerprint > 0 {
        passed.push(ATTESTED_FINGERPRINT);
    } else {
        warns.push((
            ATTESTED_FINGERPRINT,
            "no Inbound carried attested_fingerprint; without it there is no key-change protection \
             (docs/channel-adapter-guide.md section 13, item 3)"
                .to_string(),
        ));
    }
    if e.kind_unspecified == 0 {
        passed.push(CONVERSATION_KIND_SET);
    } else {
        warns.push((
            CONVERSATION_KIND_SET,
            format!(
                "{} of {} Inbound(s) left conversation_kind UNSPECIFIED; such messages are treated as group, cannot redeem link codes \
                 and are refused under dm_only (docs/channel-adapter-guide.md section 13, item 5)",
                e.kind_unspecified, e.inbounds
            ),
        ));
    }
    (passed, warns)
}

const ALL_CHECKS: [&str; 9] = [
    REGISTER_FIRST,
    NATIVE_IDENTITY,
    FEATURE_NEGOTIATION,
    IDEMPOTENCY_DEDUP,
    RECONNECT_AFTER_DROP,
    MAX_MESSAGE_BYTES,
    MISSING_CREDENTIAL_REJECTED,
    ATTACHMENTS_NEGOTIATION,
    CONSULTED_LINKS_NEGOTIATION,
];

/// Bound on any single wait for a protocol event. A hung adapter fails the
/// check it stalled on rather than hanging the test suite.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on how long a re-registration may take after a forced disconnect.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on the whole conformance session. Whatever isn't decided by then is
/// reported as a failure, never silently dropped (see `run_channel_suite`).
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct SessionState {
    report: ConformanceReport,
    g7: G7Evidence,
    connections_seen: u32,
    registered_instance_id: Option<String>,
    /// Set once, on the very first Inbound of the whole session: the fake
    /// coordinator replies with only `OutboundStart` and then closes the
    /// stream, simulating a coordinator crash mid-turn (check 5). The
    /// resulting reconnect must not be mistaken for check 4's duplicate rule,
    /// so its idempotency_key is tracked separately in `forced_drop_key`.
    forced_drop_done: bool,
    forced_drop_at: Option<Instant>,
    forced_drop_key: Option<String>,
    seen_idempotency_keys: HashSet<String>,
    /// Set the first time check 5 is decided (pass or fail). Without this,
    /// every later connection also satisfies `forced_drop_done && conn_no >
    /// 1` -- including ones caused by nothing more than this harness's own
    /// per-message CHECK_TIMEOUT closing an otherwise-healthy idle
    /// connection long after the real reconnect already succeeded. Each of
    /// those re-evaluations measures elapsed time from the *original* drop,
    /// which only grows, so a real pass would eventually get overwritten by
    /// a spurious fail. The check verdict is decided once, from the first
    /// connection after the drop, and never revisited.
    reconnect_verdict_recorded: bool,
}

fn pass_shared(state: &Arc<Mutex<SessionState>>, check: &str) {
    state.lock().unwrap().report.pass(check);
}

fn fail_shared(state: &Arc<Mutex<SessionState>>, check: &str, detail: impl Into<String>) {
    state.lock().unwrap().report.fail(check, detail);
}

fn wrap(payload: CoordinatorPayload) -> CoordinatorMsg {
    CoordinatorMsg {
        payload: Some(payload),
    }
}

/// UTF-8-safe split into at most `n` roughly-even pieces, by character count.
/// Good enough for the ASCII-only reply text this harness sends; a real
/// adapter's own chunking is whatever it likes on the way back to its users.
fn split_into_chunks(text: &str, n: usize) -> Vec<&str> {
    if text.is_empty() || n == 0 {
        return vec![text];
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let char_count = boundaries.len() - 1;
    let per = (char_count / n).max(1);
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < char_count {
        let end = (idx + per).min(char_count);
        out.push(&text[boundaries[idx]..boundaries[end]]);
        idx = end;
    }
    out
}

pub struct FakeCoordinator {
    state: Arc<Mutex<SessionState>>,
}

type SessionStream = Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

#[tonic::async_trait]
impl ChannelService for FakeCoordinator {
    type SessionStream = SessionStream;

    async fn history(
        &self,
        _request: tonic::Request<kubeclaw_proto::channel::HistoryRequest>,
    ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "History is not part of this fake",
        ))
    }

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        // Spec §3.3: the per-instance credential identifies the *connection*,
        // never something the payload claims. A connection with no
        // credential metadata is rejected outright, matching the production
        // coordinator's contract even though M1 has no broker wired in here
        // to verify the credential's *value* — only its presence is checked.
        if request
            .metadata()
            .get("x-kubeclaw-channel-credential")
            .is_none()
        {
            return Err(Status::unauthenticated(
                "missing x-kubeclaw-channel-credential metadata",
            ));
        }

        let inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(handle_connection(self.state.clone(), inbound, tx));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

async fn handle_connection(
    state: Arc<Mutex<SessionState>>,
    mut inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
) {
    let conn_no = {
        let mut s = state.lock().unwrap();
        s.connections_seen += 1;
        s.connections_seen
    };

    // Check 1: an adapter sending Inbound before Register is non-conformant.
    // This is checked passively — the harness never induces bad ordering, it
    // just insists the very first message on every connection is a Register.
    let register = match tokio::time::timeout(CHECK_TIMEOUT, inbound.next()).await {
        Ok(Some(Ok(ChannelMsg {
            payload: Some(ChannelPayload::Register(r)),
        }))) => r,
        Ok(Some(Ok(other))) => {
            fail_shared(
                &state,
                REGISTER_FIRST,
                format!("connection {conn_no}: first message was {other:?}, expected Register"),
            );
            return;
        }
        Ok(Some(Err(e))) => {
            fail_shared(
                &state,
                REGISTER_FIRST,
                format!("connection {conn_no}: transport error before Register: {e}"),
            );
            return;
        }
        Ok(None) => {
            fail_shared(
                &state,
                REGISTER_FIRST,
                format!("connection {conn_no}: stream closed before sending Register"),
            );
            return;
        }
        Err(_) => {
            fail_shared(
                &state,
                REGISTER_FIRST,
                format!("connection {conn_no}: no message received within {CHECK_TIMEOUT:?}"),
            );
            return;
        }
    };
    pass_shared(&state, REGISTER_FIRST);

    let declared = register.features.unwrap_or_default();
    let streaming = register
        .features
        .as_ref()
        .map(|f| f.streaming)
        .unwrap_or(false);
    let max_bytes = register
        .features
        .as_ref()
        .map(|f| f.max_message_bytes)
        .unwrap_or(0);

    // Check 5, verdict half: if this Register follows a forced mid-turn
    // drop and names the same instance_id, the reconnect succeeded — as
    // long as it happened inside the budget.
    {
        let mut s = state.lock().unwrap();
        if s.forced_drop_done
            && !s.reconnect_verdict_recorded
            && conn_no > 1
            && s.registered_instance_id.as_deref() == Some(register.instance_id.as_str())
        {
            let elapsed = s.forced_drop_at.map(|t| t.elapsed());
            match elapsed {
                Some(e) if e <= RECONNECT_TIMEOUT => {
                    s.reconnect_verdict_recorded = true;
                    s.report.pass(RECONNECT_AFTER_DROP);
                }
                Some(e) => {
                    s.reconnect_verdict_recorded = true;
                    s.report.fail(
                        RECONNECT_AFTER_DROP,
                        format!(
                            "re-registered after {e:?}, later than the {RECONNECT_TIMEOUT:?} budget"
                        ),
                    );
                }
                None => {}
            }
        }
        s.registered_instance_id = Some(register.instance_id.clone());
    }

    loop {
        let msg = match tokio::time::timeout(CHECK_TIMEOUT, inbound.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => break, // stream closed, errored, or went idle: nothing more to check here
        };
        let Some(ChannelPayload::Inbound(inb)) = msg.payload else {
            continue; // Ack/Error frames carry nothing this suite checks
        };
        let should_drop = handle_inbound(&state, &tx, inb, streaming, max_bytes, &declared).await;
        if should_drop {
            break; // deliberate mid-turn disconnect for check 5
        }
    }
}

/// Spec §4.5: the coordinator applies the `channel:<instance_id>` prefix to
/// `native_identity` itself; an adapter must never pre-apply it. Only that
/// specific, exact prefix is forbidden -- a native identity format that
/// happens to contain `:` or `/` for its own reasons (e.g. a Matrix mxid
/// `@user:server`, or a path-shaped id) is legitimate and must not be
/// flagged. Narrower than an earlier version of this check, which rejected
/// *any* `:` or `/` -- broader than the spec actually requires, and wrong
/// for any adapter whose native id format isn't a bare username.
fn is_pre_namespaced(native_identity: &str) -> bool {
    native_identity.starts_with("channel:")
}

/// Check 2 -- applies to EVERY `Inbound`, a CANCEL included (the coordinator derives the cancel's
/// owner from `native_identity` exactly as for a message).
fn check_native_identity(state: &Arc<Mutex<SessionState>>, inb: &Inbound) {
    // The structural defence against v1's spoofable identity bug.
    // Spec §4.5: the coordinator applies the `channel:<instance_id>` prefix
    // itself; `native_identity` must arrive un-namespaced. An adapter that
    // pre-applies that exact prefix (e.g. sends "channel:http-local/U123")
    // defeats that defence before the coordinator ever gets a chance to
    // apply it, because the coordinator has no way to tell "the adapter's
    // own namespacing" from "the real native id" — it would end up
    // prefixing an already-prefixed string, silently corrupting every
    // principal lookup for that instance. This deliberately does NOT flag
    // every `:`/`/`-bearing identity: a channel's own native id format
    // (e.g. a Matrix mxid `@user:server`) may legitimately contain either,
    // and is not what spec §4.5 is protecting against.
    if is_pre_namespaced(&inb.native_identity) {
        fail_shared(
            state,
            NATIVE_IDENTITY,
            format!(
                "Inbound.native_identity = {:?} already carries the coordinator's own \
                 channel:<instance_id> prefix; the coordinator applies that itself \
                 (spec §4.5), the adapter must never pre-apply it",
                inb.native_identity
            ),
        );
    } else {
        pass_shared(state, NATIVE_IDENTITY);
    }
}

/// Runs checks 2, 4 and 6 against one Inbound, replies per check 3's rules,
/// and returns `true` if this connection must now be force-dropped
/// (the once-per-session check-5 trigger).
async fn handle_inbound(
    state: &Arc<Mutex<SessionState>>,
    tx: &mpsc::Sender<Result<CoordinatorMsg, Status>>,
    inb: Inbound,
    streaming: bool,
    max_bytes: u32,
    declared: &Features,
) -> bool {
    // G5a: a control Inbound is not a user message: the message checks (size, idempotency,
    // feature-negotiated reply) do not apply to it, but the identity-prefix check does. Decide its own optional check and
    // reply like a coordinator with nothing to cancel.
    if inb.control != 0 {
        // The identity-prefix rule is not about messages: a CANCEL names its sender the same way.
        check_native_identity(state, &inb);
        if cancel_is_wellformed(&inb) {
            pass_shared(state, CANCEL_CONTROL);
        } else {
            fail_shared(
                state,
                CANCEL_CONTROL,
                format!(
                    "Inbound.control = {} with {} attachment(s): a CANCEL must be control = \
                     CONTROL_CANCEL (1) and carry no attachments",
                    inb.control,
                    inb.attachments.len()
                ),
            );
        }
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundStart(OutboundStart {
                turn_id: turn_id.clone(),
                conversation_ref: inb.conversation_ref.clone(),
                ..Default::default()
            }))))
            .await;
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
                turn_id,
                text: String::new(),
                attachments: vec![],
                error: Some(WireError {
                    code: "nothing_to_cancel".to_string(),
                    message: "there is nothing to cancel".to_string(),
                }),
                consulted_links: vec![],
            }))))
            .await;
        return false;
    }

    check_native_identity(state, &inb);
    {
        let mut st = state.lock().unwrap();
        st.g7.inbounds += 1;
        if looks_like_phone_number(&inb.native_identity) {
            st.g7.phone_like += 1;
        }
        if !inb.attested_fingerprint.is_empty() {
            st.g7.with_fingerprint += 1;
        }
        if inb.conversation_kind == 0 {
            st.g7.kind_unspecified += 1;
        }
    }

    // Check 6.
    if max_bytes > 0 && inb.text.len() as u32 > max_bytes {
        fail_shared(
            state,
            MAX_MESSAGE_BYTES,
            format!(
                "Inbound.text is {} bytes, exceeding the declared max_message_bytes={}",
                inb.text.len(),
                max_bytes
            ),
        );
    } else {
        pass_shared(state, MAX_MESSAGE_BYTES);
    }

    let key = inb.idempotency_key.clone();

    let force_drop = {
        let mut s = state.lock().unwrap();
        if !s.forced_drop_done {
            s.forced_drop_done = true;
            s.forced_drop_at = Some(Instant::now());
            s.forced_drop_key = Some(key.clone());
            true
        } else {
            false
        }
    };

    // Check 4. The forced-drop turn's own, expected resend is not a
    // violation — it is consumed exactly once. Any other repeat is.
    if !force_drop && !key.is_empty() {
        let mut s = state.lock().unwrap();
        let is_expected_resend = s.forced_drop_key.as_deref() == Some(key.as_str());
        if is_expected_resend {
            s.forced_drop_key = None;
            s.report.pass(IDEMPOTENCY_DEDUP);
        } else if s.seen_idempotency_keys.insert(key.clone()) {
            s.report.pass(IDEMPOTENCY_DEDUP);
        } else {
            s.report.fail(
                IDEMPOTENCY_DEDUP,
                format!(
                    "idempotency_key={key:?} produced a second Inbound with no intervening \
                     forced disconnect for that key"
                ),
            );
        }
    }

    if force_drop {
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundStart(OutboundStart {
                turn_id: "conformance-forced-drop".to_string(),
                conversation_ref: inb.conversation_ref.clone(),
                ..Default::default()
            }))))
            .await;
        return true;
    }

    // Check 3: reply exactly per the Features the adapter itself declared at
    // Register time. A non-streaming adapter gets one buffered OutboundEnd;
    // a streaming one gets Start -> N x Chunk -> End.
    //
    // IMPORTANT LIMIT: `ok` below only proves this harness's own mpsc send
    // into the reply stream succeeded -- i.e. the gRPC connection was still
    // alive when we tried to deliver these messages. An mpsc send with
    // capacity 16 succeeds essentially unconditionally while the connection
    // is up; this proves nothing about whether the adapter under test
    // actually received, parsed, or correctly rendered any of
    // OutboundStart/OutboundChunk/OutboundEnd. This harness deliberately
    // does not speak the adapter's user-facing surface (HTTP here, but a
    // third-party adapter may expose anything at all) to verify rendering
    // from this side -- that would make the harness adapter-specific, which
    // defeats the point of a protocol conformance suite. The actual
    // rendering proof (deltas concatenate to the final text; a
    // streaming:false declaration really produces zero delta events) lives
    // in `conformance/channel/tests/reference_adapter.rs`, which reads and
    // parses the real adapter's SSE body because it already knows that
    // adapter's concrete HTTP contract. Treat `feature_negotiation_honoured`
    // here as "the harness could still talk to the adapter", not as "the
    // adapter rendered the reply correctly". The same limit applies to
    // `attachments_feature_honoured` and `consulted_links_feature_honoured`
    // (R12).
    let turn_id = uuid::Uuid::new_v4().to_string();
    let reply_text = format!("echo: {}", inb.text);
    let mut ok = true;
    // Sent unconditionally, matching the real coordinator
    // (`RegistryOutboundSink::send_start`, `crates/coordinator/src/channel/
    // sink.rs`, called for every turn regardless of the `streaming` feature
    // an adapter declared at Register -- only `OutboundChunk` is gated on
    // that). Fix round 3, item 3: this harness previously sent a bare
    // `OutboundEnd` for a non-streaming reply, which no real adapter (that
    // correctly relies on `OutboundStart` to learn a turn's room, per
    // channel-matrix's `TurnRooms`) could ever route a reply from.
    ok &= tx
        .send(Ok(wrap(CoordinatorPayload::OutboundStart(OutboundStart {
            turn_id: turn_id.clone(),
            conversation_ref: inb.conversation_ref.clone(),
            ..Default::default()
        }))))
        .await
        .is_ok();
    if streaming {
        for chunk in split_into_chunks(&reply_text, 3) {
            ok &= tx
                .send(Ok(wrap(CoordinatorPayload::OutboundChunk(OutboundChunk {
                    turn_id: turn_id.clone(),
                    text_delta: chunk.to_string(),
                }))))
                .await
                .is_ok();
        }
    }
    let (attachments, consulted_links) = rich_extras_for(declared);
    ok &= tx
        .send(Ok(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
            turn_id,
            text: reply_text,
            attachments,
            error: None,
            consulted_links,
        }))))
        .await
        .is_ok();

    if ok {
        pass_shared(state, FEATURE_NEGOTIATION);
        pass_shared(state, ATTACHMENTS_NEGOTIATION);
        pass_shared(state, CONSULTED_LINKS_NEGOTIATION);
    } else {
        for check in [
            FEATURE_NEGOTIATION,
            ATTACHMENTS_NEGOTIATION,
            CONSULTED_LINKS_NEGOTIATION,
        ] {
            fail_shared(
                state,
                check,
                "the coordinator->channel stream closed while delivering the reply",
            );
        }
    }
    false
}

/// Spec §3.3 self-check: a Session call with no credential metadata at all
/// must be rejected. This does not depend on the adapter under test — the
/// harness dials its own listener to prove its own enforcement holds.
async fn check_missing_credential_rejected(state: &Arc<Mutex<SessionState>>, addr: SocketAddr) {
    let url = format!("http://{addr}");
    let outcome = tokio::time::timeout(CHECK_TIMEOUT, async {
        // `connect` here is tonic's client CONSTRUCTOR; `session` is the rpc.
        // The rpc is not named Connect precisely because these would collide.
        let mut client = ChannelServiceClient::connect(url)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let (_tx, rx) = mpsc::channel::<ChannelMsg>(1);
        client.session(ReceiverStream::new(rx)).await
    })
    .await;

    let mut s = state.lock().unwrap();
    match outcome {
        Ok(Ok(_)) => s.report.fail(
            MISSING_CREDENTIAL_REJECTED,
            "server accepted a Session stream with no x-kubeclaw-channel-credential metadata",
        ),
        Ok(Err(status)) if status.code() == tonic::Code::Unauthenticated => {
            s.report.pass(MISSING_CREDENTIAL_REJECTED)
        }
        Ok(Err(status)) => s.report.fail(
            MISSING_CREDENTIAL_REJECTED,
            format!(
                "expected Unauthenticated, got {:?}: {}",
                status.code(),
                status.message()
            ),
        ),
        Err(_) => s.report.fail(
            MISSING_CREDENTIAL_REJECTED,
            format!("no response within {CHECK_TIMEOUT:?}"),
        ),
    }
}

/// Binds an ephemeral port itself and delegates to `run_channel_suite_on`.
///
/// Kept as the published entry point (third-party adapter authors call
/// this) with its `SocketAddr` signature intact. Callers who need to learn
/// the real port with no bind/close/rebind-by-number race -- e.g. a test
/// that must pass the port to a child process -- should bind their own
/// `TcpListener` on `127.0.0.1:0` and call `run_channel_suite_on` directly.
pub async fn run_channel_suite(bind: SocketAddr) -> Result<ConformanceReport> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("fake coordinator failed to bind {bind}"))?;
    run_channel_suite_on(listener).await
}

/// Starts a fake coordinator on an already-bound listener, runs the suite
/// against whatever adapter connects, and returns the report.
///
/// Takes ownership of the listener rather than a `SocketAddr` to bind
/// itself: the listener is never closed and rebound by a discovered port
/// number, so there is no window between "bind to learn the port" and
/// "bind again to actually serve" for a concurrently running suite to
/// steal it. `run_channel_suite` above is the sugar over this for callers
/// who don't care which port they get.
///
/// A harness that cannot determine an answer must report failure, not
/// success: at the end of the fixed session window, any of the seven checks
/// that never saw enough traffic to be decided is recorded as a failure
/// naming the timeout, not silently omitted and not counted as a pass.
pub async fn run_channel_suite_on(listener: tokio::net::TcpListener) -> Result<ConformanceReport> {
    let addr = listener
        .local_addr()
        .context("bound listener has no local addr")?;
    let state = Arc::new(Mutex::new(SessionState::default()));
    let svc = FakeCoordinator {
        state: state.clone(),
    };

    let server = tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );

    check_missing_credential_rejected(&state, addr).await;

    tokio::time::sleep(SESSION_TIMEOUT).await;
    server.abort();

    let mut report = state.lock().unwrap().report.clone();
    let (g7_passed, g7_warns) = g7_verdicts(&state.lock().unwrap().g7);
    for p in g7_passed {
        report.pass(p);
    }
    for (c, d) in g7_warns {
        report.warn(c, d);
    }
    for check in ALL_CHECKS {
        let decided = report.passed.iter().any(|p| p == check)
            || report.failed.iter().any(|f| f.check == check);
        if !decided {
            report.failed.push(Finding {
                check: check.to_string(),
                detail: format!(
                    "no evidence observed before the {SESSION_TIMEOUT:?} session timeout"
                ),
            });
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_is_wellformed_only_as_control_one_without_attachments() {
        let base = Inbound::default();
        assert!(cancel_is_wellformed(&Inbound {
            control: Control::Cancel as i32,
            ..base.clone()
        }));
        // control 0 is a message, not a cancel; an unknown value and attachments are malformed.
        assert!(!cancel_is_wellformed(&base));
        assert!(!cancel_is_wellformed(&Inbound {
            control: 7,
            ..base.clone()
        }));
        assert!(!cancel_is_wellformed(&Inbound {
            control: Control::Cancel as i32,
            attachments: vec![AttachmentRef::default()],
            ..base
        }));
    }

    #[test]
    fn phone_number_shaped_identities_are_recognised_and_account_ids_are_not() {
        for phone in [
            "+15551234567",
            "+44 20 7946 0958",
            "(555) 123-4567",
            "555-123-4567",
            "+491701234567",
        ] {
            assert!(looks_like_phone_number(phone), "{phone}");
        }
        for ok in [
            "15551234567",
            "0b1c2d3e-0000-4000-8000-00000000000a",
            "U123ABC",
            "@alice:example.org",
            "e2e-user",
            "1234",
            "123456789012345678901234567890",
            "",
        ] {
            assert!(!looks_like_phone_number(ok), "{ok:?}");
        }
    }

    #[test]
    fn g7_verdicts_pass_a_compliant_adapter_and_warn_on_each_sloppy_habit_without_failing_anything()
    {
        let good = G7Evidence {
            inbounds: 3,
            phone_like: 0,
            with_fingerprint: 3,
            kind_unspecified: 0,
        };
        let (passed, warns) = g7_verdicts(&good);
        assert_eq!(
            passed,
            [
                NATIVE_IDENTITY_STABLE,
                ATTESTED_FINGERPRINT,
                CONVERSATION_KIND_SET
            ]
        );
        assert!(warns.is_empty());
        let sloppy = G7Evidence {
            inbounds: 3,
            phone_like: 2,
            with_fingerprint: 0,
            kind_unspecified: 3,
        };
        let (passed, warns) = g7_verdicts(&sloppy);
        assert!(passed.is_empty());
        assert_eq!(
            warns.iter().map(|w| w.0).collect::<Vec<_>>(),
            [
                NATIVE_IDENTITY_STABLE,
                ATTESTED_FINGERPRINT,
                CONVERSATION_KIND_SET
            ]
        );
        // No evidence at all decides nothing.
        assert_eq!(g7_verdicts(&G7Evidence::default()), (vec![], vec![]));
        let mixed = G7Evidence {
            inbounds: 4,
            phone_like: 0,
            with_fingerprint: 1,
            kind_unspecified: 1,
        };
        let (passed, warns) = g7_verdicts(&mixed);
        assert!(
            passed.contains(&ATTESTED_FINGERPRINT)
                && warns.iter().any(|w| w.0 == CONVERSATION_KIND_SET)
        );
    }

    #[test]
    fn a_channel_prefixed_identity_is_rejected_control_an_mxid_shaped_identity_is_accepted() {
        assert!(is_pre_namespaced("channel:U1"));
        assert!(is_pre_namespaced("channel:http-local/U123"));
        // Positive controls: identities that merely contain ':' or '/' for
        // their own reasons (not the coordinator's own prefix) must pass --
        // this is the whole reason check 2 was narrowed (fix round 1, item
        // 2): a Matrix mxid legitimately contains ':', and a channel-http
        // style bare username never does.
        assert!(!is_pre_namespaced("@alice:kubeclaw.example"));
        assert!(!is_pre_namespaced("U123"));
        assert!(!is_pre_namespaced("some/path-shaped-id"));
        // "channel" without the colon is not the forbidden prefix either.
        assert!(!is_pre_namespaced("channel-U1"));
    }
}

#[cfg(test)]
mod rich_tests {
    use super::*;
    use kubeclaw_proto::channel::Features;

    #[test]
    fn the_harness_sends_only_the_extras_the_adapter_declared() {
        for (att, lnk) in [(false, false), (true, false), (false, true), (true, true)] {
            let f = Features {
                attachments: att,
                consulted_links: lnk,
                ..Default::default()
            };
            let (a, l) = rich_extras_for(&f);
            assert_eq!(a.len(), usize::from(att), "attachments declared={att}");
            assert_eq!(l.len(), usize::from(lnk), "links declared={lnk}");
        }
        let (a, l) = rich_extras_for(&Features {
            attachments: true,
            consulted_links: true,
            ..Default::default()
        });
        assert_eq!(a[0].sha256, HARNESS_ATTACHMENT_SHA256);
        assert_eq!(a[0].uri, format!("blob:sha256:{HARNESS_ATTACHMENT_SHA256}"));
        assert_eq!(l[0].uri, "https://example.com/source");
    }

    #[test]
    fn there_are_nine_checks_and_the_new_names_are_stable() {
        assert_eq!(ALL_CHECKS.len(), 9);
        assert_eq!(ATTACHMENTS_NEGOTIATION, "attachments_feature_honoured");
        assert_eq!(
            CONSULTED_LINKS_NEGOTIATION,
            "consulted_links_feature_honoured"
        );
    }
}

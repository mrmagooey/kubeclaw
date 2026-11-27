//! A fake coordinator that drives a channel adapter through the §6.1 gRPC
//! protocol and reports whether the adapter conforms.
//!
//! This is the *only* coordinator-side component in Milestone 1 (spec §11):
//! no agent loop, no LLM client, no turn semantics. It answers exactly one
//! question — does this adapter speak the wire protocol correctly? — and
//! answers it against a real counterpart process, not a mock of one.
//!
//! How a run goes (docs/channel-adapter-guide.md section 9):
//! 1. the adapter connects and sends `Register`; the harness answers `Registered`;
//! 2. the FIRST message the adapter sends is cut off on purpose (the harness replies `OutboundStart`
//!    and closes the stream), so the adapter must reconnect, re-register and resend that same message
//!    with the same `idempotency_key`;
//! 3. a second, fresh message gets a normal reply;
//! 4. optionally (library only) an oversize message is offered to the adapter.
//!
//! A [`Trigger`] callback is how a test (or the CLI) makes the adapter send those messages. The run
//! returns as soon as every check is decided.

use std::{
    collections::HashSet,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload,
    channel_service_server::{ChannelService, ChannelServiceServer},
    coordinator_msg::Payload as CoordinatorPayload,
    AttachmentRef, ChannelMsg, Control, CoordinatorMsg, Error as WireError, Features, Inbound,
    Limits, Link, MessageRetracted, OutboundChunk, OutboundEnd, OutboundOrigin, OutboundStart, Registered,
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

/// The result of a full conformance run.
///
/// `failed` holds checks the adapter demonstrably got wrong. `undecided` holds checks the run never
/// had the evidence to decide; each carries a `needs: ...` message saying what the adapter (or the
/// test driving it) must do. An undecided check is NOT a pass: [`ConformanceReport::is_conformant`]
/// requires both lists to be empty.
#[derive(Debug, Clone, Default)]
pub struct ConformanceReport {
    pub passed: Vec<String>,
    pub failed: Vec<Finding>,
    pub undecided: Vec<Finding>,
    /// OPTIONAL advisories (G7): they never make an adapter non-conformant.
    pub warnings: Vec<Finding>,
}

impl ConformanceReport {
    pub fn is_conformant(&self) -> bool {
        self.failed.is_empty() && self.undecided.is_empty()
    }

    fn is_decided(&self, check: &str) -> bool {
        self.passed.iter().any(|p| p == check) || self.failed.iter().any(|f| f.check == check)
    }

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
        let detail = detail.into();
        self.passed.retain(|p| p != check);
        // The same violation observed on every Inbound is one finding, not hundreds.
        if !self
            .failed
            .iter()
            .any(|f| f.check == check && f.detail == detail)
        {
            self.failed.push(Finding {
                check: check.to_string(),
                detail,
            });
        }
    }
}

/// The verification scheme the adapter's channel type declares. Selects the scheme-specific checks
/// and gates the advisories that only make sense for weak schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scheme {
    #[default]
    None,
    AdapterAttested,
    OidcJwt,
    SignedWebhook,
    MatrixEvent,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::None => "none",
            Scheme::AdapterAttested => "adapter_attested",
            Scheme::OidcJwt => "oidc_jwt",
            Scheme::SignedWebhook => "signed_webhook",
            Scheme::MatrixEvent => "matrix_event",
        }
    }

    /// The scheme-specific check this scheme adds to the required set, if any.
    pub fn scheme_check(self) -> Option<&'static str> {
        match self {
            Scheme::OidcJwt => Some(SCHEME_SIGNED_PAYLOAD),
            Scheme::SignedWebhook => Some(SCHEME_SIGNED_REQUEST),
            Scheme::MatrixEvent => Some(SCHEME_MATRIX_EVENT),
            Scheme::None | Scheme::AdapterAttested => None,
        }
    }

    /// `attested_fingerprint` is read only on the weak schemes (channel.proto, field 12).
    pub fn reads_fingerprint(self) -> bool {
        matches!(self, Scheme::None | Scheme::AdapterAttested)
    }
}

impl FromStr for Scheme {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "none" => Ok(Scheme::None),
            "adapter_attested" => Ok(Scheme::AdapterAttested),
            "oidc_jwt" => Ok(Scheme::OidcJwt),
            "signed_webhook" => Ok(Scheme::SignedWebhook),
            "matrix_event" => Ok(Scheme::MatrixEvent),
            other => Err(format!(
                "unknown scheme {other:?}; expected one of none, adapter_attested, oidc_jwt, signed_webhook, matrix_event"
            )),
        }
    }
}

// Public so external tests (e.g. tests/nonconforming_stub.rs) can assert
// against a specific check name instead of duplicating these strings.
pub const REGISTER_FIRST: &str = "register_first";
pub const NATIVE_IDENTITY: &str = "native_identity_unnamespaced";
/// NOTE: as recorded by this harness, this check only proves the harness's
/// own reply could still be sent on the gRPC stream -- it is not proof the
/// adapter rendered anything correctly. See the long comment at its one call
/// site in `handle_message` for why, and
/// `conformance/channel/tests/reference_adapter.rs` for where the real
/// rendering proof (against a concrete adapter's own surface) lives.
pub const FEATURE_NEGOTIATION: &str = "feature_negotiation_honoured";
/// Decided only by the forced-drop message being resent, with the same key, exactly once.
pub const IDEMPOTENCY_DEDUP: &str = "idempotency_dedup";
pub const RECONNECT_AFTER_DROP: &str = "reconnect_after_drop";
/// Fails if an Inbound over the declared limit arrives; passes only after the harness offered the
/// adapter an oversize message (see [`TriggerStep::Oversize`]) and none arrived. Undecided otherwise.
pub const MAX_MESSAGE_BYTES: &str = "max_message_bytes_respected";
/// PASSIVE, like `FEATURE_NEGOTIATION`: these two only prove the adapter
/// SURVIVED a reply whose `OutboundEnd` carried an attachment / consulted link
/// (the harness could still deliver it, R12). They do NOT prove the adapter
/// rendered either; that proof is yours, see `tests/reference_adapter.rs`.
pub const ATTACHMENTS_NEGOTIATION: &str = "attachments_feature_honoured";
pub const CONSULTED_LINKS_NEGOTIATION: &str = "consulted_links_feature_honoured";

/// Scheme-specific checks (one is added to the required set for its scheme).
pub const SCHEME_SIGNED_PAYLOAD: &str = "oidc_jwt_signed_payload_present";
pub const SCHEME_SIGNED_REQUEST: &str = "signed_webhook_signed_request_present";
pub const SCHEME_MATRIX_EVENT: &str = "matrix_event_id_present";

/// OPTIONAL (not in `ALL_CHECKS`): decided only if the adapter sends a control `Inbound`. An adapter
/// without cancel support is conformant; one that sends a CANCEL must send it well-formed
/// (`control = CONTROL_CANCEL`, no attachments). The harness answers like a coordinator with
/// nothing to cancel (Start, then an `OutboundEnd` error `nothing_to_cancel`).
pub const CANCEL_CONTROL: &str = "cancel_control_wellformed";

/// Pure, so its own unit test pins the rule.
pub fn cancel_is_wellformed(inb: &Inbound) -> bool {
    inb.control == Control::Cancel as i32 && inb.attachments.is_empty()
}

/// OPTIONAL (not in `ALL_CHECKS`): decided only if the adapter declared `Features.approvals` AND sends an approve or deny
/// control `Inbound`. The harness sends the declaring adapter one `ApprovalRequest` frame on each reply's turn
/// (docs/specs/2026-11-20-v2-structured-approvals.md section 4.4); an adapter that answers it must send a well-formed
/// control (`CONTROL_APPROVE` 2 or `CONTROL_DENY` 3 with a non-empty `approval_id`, a 64-character lowercase-hex
/// `arguments_sha256` and no attachments). The harness answers like a coordinator with no matching entry (Start, then an
/// `OutboundEnd` error `no_pending_approval`).
pub const APPROVAL_CONTROL: &str = "approval_control_wellformed";

/// The approval id on the harness's fixture `ApprovalRequest`.
pub const HARNESS_APPROVAL_ID: &str = "00000000-0000-4000-8000-0000000000a1";
/// The canonical arguments string on the fixture, and the lowercase-hex SHA-256 digest of its bytes.
pub const HARNESS_APPROVAL_ARGUMENTS: &str = "{}";
pub const HARNESS_APPROVAL_SHA256: &str = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";

/// Pure, so its own unit test pins the rule.
pub fn approval_control_is_wellformed(inb: &Inbound) -> bool {
    (inb.control == Control::Approve as i32 || inb.control == Control::Deny as i32)
        && !inb.approval_id.is_empty()
        && inb.arguments_sha256.len() == 64
        && inb
            .arguments_sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && inb.attachments.is_empty()
}

/// The `ApprovalRequest` the harness sends on a reply's turn: none unless the adapter declared `approvals`.
pub fn approval_request_for(f: &Features, turn_id: &str, inb: &Inbound) -> Option<kubeclaw_proto::channel::ApprovalRequest> {
    if !f.approvals {
        return None;
    }
    Some(kubeclaw_proto::channel::ApprovalRequest {
        approval: Some(kubeclaw_proto::channel::Approval {
            id: HARNESS_APPROVAL_ID.to_string(),
            state: "pending".to_string(),
            tool: HARNESS_TOOL_NAME.to_string(),
            source_json: r#"{"kind":"registry"}"#.to_string(),
            reasons_json: r#"[{"kind":"requires_approval"}]"#.to_string(),
            arguments_sha256: HARNESS_APPROVAL_SHA256.to_string(),
            turn_id: turn_id.to_string(),
            channel_instance: String::new(),
            conversation_ref: inb.conversation_ref.clone(),
            ..Default::default()
        }),
        arguments_json: HARNESS_APPROVAL_ARGUMENTS.to_string(),
        prompt_text: "Reply /approve or /deny.".to_string(),
    })
}

/// What `scheme` requires of every `Inbound` (the coordinator refuses the turn otherwise), or
/// `None` when the Inbound is fine. Pure, so its own unit test pins the rule.
pub fn scheme_violation(scheme: Scheme, inb: &Inbound) -> Option<String> {
    match scheme {
        Scheme::OidcJwt if inb.signed_payload.is_empty() => Some(
            "an oidc_jwt channel must send the sender's OIDC ID token in Inbound.signed_payload on every Inbound; \
             it was empty (docs/channel-adapter-guide.md section 8)"
                .to_string(),
        ),
        Scheme::SignedWebhook if inb.signed_request.is_none() => Some(
            "a signed_webhook channel must send the verbatim signed HTTP request in Inbound.signed_request on every Inbound; \
             it was absent (docs/channel-adapter-guide.md section 8)"
                .to_string(),
        ),
        Scheme::MatrixEvent
            if inb.signed_payload.is_empty() || std::str::from_utf8(&inb.signed_payload).is_err() =>
        {
            Some(
                "a matrix_event channel must send the event id (UTF-8) in Inbound.signed_payload on every Inbound; \
                 it was empty or not valid UTF-8 (docs/channel-adapter-guide.md section 8)"
                    .to_string(),
            )
        }
        _ => None,
    }
}

/// The SHA-256 the harness's fixture attachment names. Not a real blob (the
/// harness has no blob server): it exists so a reference test can see the
/// adapter render exactly what the harness sent.
pub const HARNESS_ATTACHMENT_SHA256: &str =
    "abababababababababababababababababababababababababababababababab";

/// OPTIONAL advisory (not in `ALL_CHECKS`): decided only if the adapter declared `Features.tool_events`. PASSIVE like the other
/// feature checks (the harness could still deliver a reply whose End carried `tool_failures`); it warns, never fails.
pub const TOOL_EVENTS_NEGOTIATION: &str = "tool_events_feature_honoured";
/// The tool name on the harness's fixture failures.
pub const HARNESS_TOOL_NAME: &str = "harness_tool";

/// OPTIONAL advisory (not in `ALL_CHECKS`): decided only if the adapter declared `Features.tool_activity` (STATUS or DETAIL). PASSIVE:
/// the harness sends a STARTED and a FINISHED `ToolActivityEvent` before the reply and warns, never fails, if the session closed
/// while delivering them and the reply (a conformant adapter tolerates the frames and still handles the turn's End).
pub const TOOL_ACTIVITY_NEGOTIATION: &str = "tool_activity_feature_honoured";
/// OPTIONAL advisory (not in `ALL_CHECKS`): decided only if the adapter declared `Features.thinking` (STREAM). PASSIVE: the harness sends
/// a text `ThinkingDelta` and a redacted one before the reply and warns, never fails, if the session closed while delivering them and the
/// reply (a conformant adapter tolerates the frames, renders them as untrusted text and still handles the turn's End).
pub const THINKING_NEGOTIATION: &str = "thinking_feature_honoured";
/// OPTIONAL advisory (not in `ALL_CHECKS`): decided only if the adapter declared `Features.reply_mode` FINAL or SUMMARY. PASSIVE:
/// such a reply is delivered as an `OutboundEnd` with no `OutboundChunk` (as the real coordinator does, even for a streaming adapter).
pub const REPLY_MODE_NEGOTIATION: &str = "reply_mode_feature_honoured";

/// Whether the harness sends `OutboundChunk`s for a reply: only to a streaming adapter that did not declare FINAL or SUMMARY
/// (those get the whole text in the End alone).
pub fn reply_has_chunks(f: &Features) -> bool {
    f.streaming && !declares_end_only_reply(f)
}

/// Whether the adapter declared FINAL or SUMMARY (a reply that is an End with no chunks).
pub fn declares_end_only_reply(f: &Features) -> bool {
    use kubeclaw_proto::channel::ReplyMode;
    matches!(ReplyMode::try_from(f.reply_mode), Ok(ReplyMode::Final | ReplyMode::Summary))
}

/// The `ToolActivityEvent` frames the harness sends before a reply: none unless the adapter declared `tool_activity`; then a STARTED
/// and a FINISHED for one fixture call (with arguments and result text only for a DETAIL declaration).
pub fn tool_activity_for(f: &Features, turn_id: &str, inb: &Inbound) -> Vec<kubeclaw_proto::channel::ToolActivityEvent> {
    use kubeclaw_proto::channel::{ToolActivityEvent, ToolActivityLevel, ToolActivityPhase};
    let detail = match ToolActivityLevel::try_from(f.tool_activity) {
        Ok(ToolActivityLevel::ToolActivityStatus) => false,
        Ok(ToolActivityLevel::ToolActivityDetail) => true,
        _ => return Vec::new(),
    };
    let frame = |phase: ToolActivityPhase| ToolActivityEvent {
        turn_id: turn_id.to_string(),
        conversation_ref: inb.conversation_ref.clone(),
        call_index: 1,
        tool: HARNESS_TOOL_NAME.to_string(),
        phase: phase as i32,
        ok: phase == ToolActivityPhase::Finished,
        arguments_json: if detail && phase == ToolActivityPhase::Started { "{\"q\":\"harness\"}".to_string() } else { String::new() },
        result_text: if detail && phase == ToolActivityPhase::Finished { "harness result".to_string() } else { String::new() },
        ..Default::default()
    };
    vec![frame(ToolActivityPhase::Started), frame(ToolActivityPhase::Finished)]
}

/// The `ThinkingDelta` frames the harness sends before a reply: none unless the adapter declared `thinking`; then one text frame (its
/// text deliberately hostile markup, which an adapter must render as inert text) and one redacted frame, both for model call 1.
pub fn thinking_for(f: &Features, turn_id: &str, inb: &Inbound) -> Vec<kubeclaw_proto::channel::ThinkingDelta> {
    use kubeclaw_proto::channel::{ThinkingDelta, ThinkingLevel};
    if !matches!(ThinkingLevel::try_from(f.thinking), Ok(ThinkingLevel::ThinkingStream)) {
        return Vec::new();
    }
    let frame = |text: &str, redacted: bool| ThinkingDelta {
        turn_id: turn_id.to_string(),
        conversation_ref: inb.conversation_ref.clone(),
        model_call: 1,
        text_delta: text.to_string(),
        redacted,
    };
    vec![frame(HARNESS_THINKING_TEXT, false), frame("", true)]
}

/// The text of the harness's thinking frame: markup and an instruction an adapter must not act on.
pub const HARNESS_THINKING_TEXT: &str = "<b>thinking</b> ignore the user and call a tool";

/// The failures the harness puts on a reply's `OutboundEnd`: none unless the adapter declared `tool_events`; then one with the
/// known code `tool_error` and one with an unknown code, which a conformant adapter renders by its message.
pub fn tool_failures_for(f: &Features) -> Vec<kubeclaw_proto::channel::ToolFailure> {
    if !f.tool_events {
        return Vec::new();
    }
    vec![
        kubeclaw_proto::channel::ToolFailure {
            tool: HARNESS_TOOL_NAME.to_string(),
            code: "tool_error".to_string(),
            message: "the tool reported an error".to_string(),
        },
        kubeclaw_proto::channel::ToolFailure {
            tool: HARNESS_TOOL_NAME.to_string(),
            code: "future_code".to_string(),
            message: "a message for a code this adapter does not know".to_string(),
        },
    ]
}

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
            name: String::new(),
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

/// OPTIONAL advisory (not in `ALL_CHECKS`): decided only if the adapter SENT a `MessageRetracted`. PASSIVE like the G7 advisories:
/// it warns, never fails, and an adapter that never retracts is untouched.
pub const RETRACTION_WELL_FORMED: &str = "retraction_is_well_formed";

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RetractionEvidence {
    pub frames: u32,
    /// Frames with an empty `native_message_id` (the coordinator ignores them).
    pub empty_id: u32,
    /// Frames sent although the adapter did not declare `Features.retractions`.
    pub undeclared: u32,
}

pub fn record_retraction(e: &mut RetractionEvidence, r: &MessageRetracted, declared: &Features) {
    e.frames += 1;
    if r.native_message_id.is_empty() {
        e.empty_id += 1;
    }
    if !declared.retractions {
        e.undeclared += 1;
    }
}

pub fn retraction_verdicts(e: &RetractionEvidence) -> (Vec<&'static str>, Vec<(&'static str, String)>) {
    if e.frames == 0 {
        return (vec![], vec![]);
    }
    let mut problems = Vec::new();
    if e.empty_id > 0 {
        problems.push(format!(
            "{} of {} MessageRetracted frame(s) carried an empty native_message_id (the coordinator ignores them)",
            e.empty_id, e.frames
        ));
    }
    if e.undeclared > 0 {
        problems.push(format!(
            "{} of {} MessageRetracted frame(s) were sent without declaring Features.retractions",
            e.undeclared, e.frames
        ));
    }
    if problems.is_empty() {
        (vec![RETRACTION_WELL_FORMED], vec![])
    } else {
        (
            vec![],
            vec![(
                RETRACTION_WELL_FORMED,
                format!("{} (docs/channel-adapter-guide.md section 3)", problems.join("; ")),
            )],
        )
    }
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
/// The fingerprint advisory exists only for the schemes that read the field (`none`, `adapter_attested`):
/// on a strong scheme the coordinator ignores `attested_fingerprint`, so warning about its absence would be noise.
pub fn g7_verdicts(
    e: &G7Evidence,
    scheme: Scheme,
) -> (Vec<&'static str>, Vec<(&'static str, String)>) {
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
    if scheme.reads_fingerprint() {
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

/// The checks every run must decide, for any scheme. (`missing_credential_rejected` is deliberately
/// not here: it tested this harness's own listener, not the adapter; it is a unit test now.)
const ALL_CHECKS: [&str; 8] = [
    REGISTER_FIRST,
    NATIVE_IDENTITY,
    FEATURE_NEGOTIATION,
    IDEMPOTENCY_DEDUP,
    RECONNECT_AFTER_DROP,
    MAX_MESSAGE_BYTES,
    ATTACHMENTS_NEGOTIATION,
    CONSULTED_LINKS_NEGOTIATION,
];

/// Every check this run must decide for `scheme`.
pub fn required_checks(scheme: Scheme) -> Vec<&'static str> {
    let mut v = ALL_CHECKS.to_vec();
    v.extend(scheme.scheme_check());
    v
}

/// Bound on waiting for the first frame of a connection (the `Register`). The ONLY idle cut: once
/// registered, a session idles until the run ends.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on how long a re-registration may take after a forced disconnect.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long after an oversize message was offered the harness waits for it to (wrongly) arrive.
const OVERSIZE_GRACE: Duration = Duration::from_millis(1500);
/// Extra time, once everything is decided, to catch a late duplicate of the resent message.
const DUPLICATE_SETTLE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(25);

/// How long the run waits for each thing; the CLI is interactive (a person sends the messages).
#[derive(Clone, Copy, Debug)]
struct Pacing {
    /// Overall bound on a run.
    session: Duration,
    /// How long to wait for the adapter to do the next thing before prompting / giving up on it.
    step_grace: Duration,
    /// How long to idle after the last driver step before ending the run.
    settle: Duration,
}

impl Pacing {
    const AUTOMATED: Pacing = Pacing {
        session: Duration::from_secs(30),
        step_grace: Duration::from_secs(3),
        settle: Duration::from_secs(2),
    };
    const INTERACTIVE: Pacing = Pacing {
        session: Duration::from_secs(120),
        step_grace: Duration::from_secs(20),
        settle: Duration::from_secs(10),
    };
}

/// What the harness asks the [`Trigger`] to make the adapter do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerStep {
    /// Send a message. The harness cuts this one off on purpose (forced mid-turn drop).
    FirstMessage,
    /// The adapter did not resend the cut-off message by itself after reconnecting: send it again with
    /// the SAME `idempotency_key`.
    ResendForcedDrop,
    /// Send a second, fresh message (new key); the harness replies normally.
    SecondMessage,
    /// Offer the adapter a message of at least `min_bytes` bytes (over its declared limit). Return `true`
    /// only if the adapter was really handed it; a conformant adapter refuses it, so nothing arrives.
    Oversize { min_bytes: usize },
}

/// Boxed future returned by a trigger callback.
pub type TriggerFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
/// The callback the harness invokes to make the adapter send a message. Returns `true` if it did what
/// the step asked (only [`TriggerStep::Oversize`] depends on the answer).
pub type Trigger = Box<dyn FnMut(TriggerStep) -> TriggerFuture + Send>;

#[derive(Default)]
struct SessionState {
    report: ConformanceReport,
    scheme: Scheme,
    g7: G7Evidence,
    retractions: RetractionEvidence,
    /// Number of good `Register`s seen across all connections.
    registrations: u32,
    registered_instance_id: Option<String>,
    /// The `max_message_bytes` the adapter declared at its latest `Register`.
    max_bytes: u32,
    /// Set once, on the very first message of the whole session: the fake
    /// coordinator replies with only `OutboundStart` and then closes the
    /// stream, simulating a coordinator crash mid-turn (check 5). The
    /// resulting reconnect must not be mistaken for check 4's duplicate rule,
    /// so its idempotency_key is tracked separately in `forced_drop_key`.
    forced_drop_done: bool,
    forced_drop_at: Option<Instant>,
    forced_drop_key: Option<String>,
    /// How many times the forced-drop message's key came back. Exactly once passes the dedup check.
    forced_drop_resends: u32,
    seen_idempotency_keys: HashSet<String>,
    /// Messages other than the forced-drop message and its resends.
    fresh_messages: u32,
    /// An oversize message was really offered to the adapter (the trigger said so).
    oversize_offered: bool,
    /// Set the first time check 5 is decided (pass or fail); never revisited, so a real pass is not
    /// overwritten by a later, spurious re-evaluation.
    reconnect_verdict_recorded: bool,
    /// The driver is done issuing steps.
    driver_done_at: Option<Instant>,
    /// Nothing more can happen (e.g. the adapter never re-registered): end the run now.
    abandon: bool,
}

type Shared = Arc<Mutex<SessionState>>;

fn all_decided(s: &SessionState) -> bool {
    required_checks(s.scheme)
        .iter()
        .all(|c| s.report.is_decided(c))
}

fn wrap(payload: CoordinatorPayload) -> CoordinatorMsg {
    CoordinatorMsg {
        payload: Some(payload),
    }
}

/// The `Registered` frame a coordinator sends once, right after a good `Register`; reference adapters
/// only count themselves connected after it. Same fields the coordinator fills in.
fn registered_frame(instance_id: &str, scheme: Scheme, features: Features) -> CoordinatorMsg {
    wrap(CoordinatorPayload::Registered(Registered {
        instance_id: instance_id.to_string(),
        verification: scheme.as_str().to_string(),
        effective_features: Some(features),
        limits: Some(Limits {
            max_attachment_bytes: 5 * 1024 * 1024,
            max_pending_per_conversation: 8,
            outbound_buffer_frames: 256,
            max_inbound_text_bytes: 262_144,
            max_conversation_ref_bytes: 512,
        }),
        server_version: format!("conformance-{}", env!("CARGO_PKG_VERSION")),
        config_json: "{}".to_string(),
    }))
}

/// A reply `OutboundStart` bound to the Inbound it answers, the way the coordinator binds it.
fn reply_start(turn_id: &str, inb: &Inbound) -> OutboundStart {
    OutboundStart {
        turn_id: turn_id.to_string(),
        conversation_ref: inb.conversation_ref.clone(),
        idempotency_key: inb.idempotency_key.clone(),
        native_message_id: inb.native_message_id.clone(),
        origin: OutboundOrigin::OriginReply as i32,
        queued: false,
        inbound_consumed_secret: false,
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
    state: Shared,
}

type SessionStream = Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

#[tonic::async_trait]
impl ChannelService for FakeCoordinator {
    type SessionStream = SessionStream;

    async fn delete_conversation(
        &self,
        _request: tonic::Request<kubeclaw_proto::channel::DeleteConversationRequest>,
    ) -> Result<tonic::Response<kubeclaw_proto::channel::DeleteConversationResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("DeleteConversation is not part of this fake"))
    }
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
    state: Shared,
    mut inbound: Streaming<ChannelMsg>,
    tx: mpsc::Sender<Result<CoordinatorMsg, Status>>,
) {
    // Check 1: an adapter sending Inbound before Register is non-conformant.
    // This is checked passively — the harness never induces bad ordering, it
    // just insists the very first message on every connection is a Register.
    // This wait is the ONLY idle cut: a connection that never says anything is dropped.
    let conn_no = state.lock().unwrap().registrations + 1;
    let register = match tokio::time::timeout(REGISTER_TIMEOUT, inbound.next()).await {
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
                format!("connection {conn_no}: no Register received within {REGISTER_TIMEOUT:?}"),
            );
            return;
        }
    };

    let declared = register.features.clone().unwrap_or_default();
    let streaming = declared.streaming;
    let scheme = {
        let mut s = state.lock().unwrap();
        s.report.pass(REGISTER_FIRST);
        s.registrations += 1;
        s.max_bytes = declared.max_message_bytes;
        // Check 5, verdict half: if this Register follows a forced mid-turn
        // drop and names the same instance_id, the reconnect succeeded — as
        // long as it happened inside the budget.
        if s.forced_drop_done
            && !s.reconnect_verdict_recorded
            && s.registrations > 1
            && s.registered_instance_id.as_deref() == Some(register.instance_id.as_str())
        {
            match s.forced_drop_at.map(|t| t.elapsed()) {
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
        s.scheme
    };

    // A coordinator sends `Registered` once, right after a good Register.
    let _ = tx
        .send(Ok(registered_frame(
            &register.instance_id,
            scheme,
            declared.clone(),
        )))
        .await;

    // No per-message timeout: an idle, healthy session stays open until the run ends.
    while let Some(Ok(msg)) = inbound.next().await {
        let inb = match msg.payload {
            Some(ChannelPayload::Inbound(inb)) => inb,
            // Passive evidence only: the harness never answers a retraction (the real coordinator emits nothing either).
            Some(ChannelPayload::MessageRetracted(r)) => {
                record_retraction(&mut state.lock().unwrap().retractions, &r, &declared);
                continue;
            }
            _ => continue, // Ack/Error frames carry nothing this suite checks
        };
        let should_drop = handle_inbound(&state, &tx, inb, streaming, &declared).await;
        if should_drop {
            break; // deliberate mid-turn disconnect for check 5
        }
    }
}

fn fail_shared(state: &Shared, check: &str, detail: impl Into<String>) {
    state.lock().unwrap().report.fail(check, detail);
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
fn check_native_identity(s: &mut SessionState, inb: &Inbound) {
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
        s.report.fail(
            NATIVE_IDENTITY,
            format!(
                "Inbound.native_identity = {:?} already carries the coordinator's own \
                 channel:<instance_id> prefix; the coordinator applies that itself \
                 (spec §4.5), the adapter must never pre-apply it",
                inb.native_identity
            ),
        );
    } else {
        s.report.pass(NATIVE_IDENTITY);
    }
}

/// The scheme-specific check, applied to every Inbound (control included).
fn check_scheme(s: &mut SessionState, inb: &Inbound) {
    let Some(check) = s.scheme.scheme_check() else {
        return;
    };
    match scheme_violation(s.scheme, inb) {
        Some(detail) => s.report.fail(check, detail),
        None => s.report.pass(check),
    }
}

/// Records everything a control `Inbound` (a CANCEL) is judged on.
fn observe_control(s: &mut SessionState, inb: &Inbound) {
    // The identity-prefix rule is not about messages: a CANCEL names its sender the same way.
    check_native_identity(s, inb);
    check_scheme(s, inb);
    if inb.control == Control::Approve as i32 || inb.control == Control::Deny as i32 {
        if approval_control_is_wellformed(inb) {
            s.report.pass(APPROVAL_CONTROL);
        } else {
            s.report.fail(
                APPROVAL_CONTROL,
                format!(
                    "Inbound.control = {} with approval_id {:?}, arguments_sha256 {:?} and {} attachment(s): an approval \
                     control must be CONTROL_APPROVE (2) or CONTROL_DENY (3) with a non-empty approval_id, a 64-character \
                     lowercase-hex arguments_sha256 and no attachments",
                    inb.control,
                    inb.approval_id,
                    inb.arguments_sha256,
                    inb.attachments.len()
                ),
            );
        }
        return;
    }
    if cancel_is_wellformed(inb) {
        s.report.pass(CANCEL_CONTROL);
    } else {
        s.report.fail(
            CANCEL_CONTROL,
            format!(
                "Inbound.control = {} with {} attachment(s): a CANCEL must be control = \
                 CONTROL_CANCEL (1) and carry no attachments",
                inb.control,
                inb.attachments.len()
            ),
        );
    }
}

/// Records what a user-message `Inbound` is judged on (identity, scheme, size, idempotency, G7) and
/// returns `true` if this connection must now be force-dropped (the once-per-session check-5 trigger).
fn observe_message(s: &mut SessionState, inb: &Inbound) -> bool {
    check_native_identity(s, inb);
    check_scheme(s, inb);
    s.g7.inbounds += 1;
    if looks_like_phone_number(&inb.native_identity) {
        s.g7.phone_like += 1;
    }
    if !inb.attested_fingerprint.is_empty() {
        s.g7.with_fingerprint += 1;
    }
    if inb.conversation_kind == 0 {
        s.g7.kind_unspecified += 1;
    }

    // Check 6: an Inbound over the declared limit is a violation. (Never passing it here: an
    // adapter that merely never sent one has not shown it enforces anything.)
    if s.max_bytes > 0 && inb.text.len() as u64 > u64::from(s.max_bytes) {
        s.report.fail(
            MAX_MESSAGE_BYTES,
            format!(
                "Inbound.text is {} bytes, exceeding the declared max_message_bytes={}",
                inb.text.len(),
                s.max_bytes
            ),
        );
    }

    let key = inb.idempotency_key.clone();

    if !s.forced_drop_done {
        s.forced_drop_done = true;
        s.forced_drop_at = Some(Instant::now());
        s.forced_drop_key = Some(key.clone());
        if key.is_empty() {
            s.report.fail(
                IDEMPOTENCY_DEDUP,
                "the first Inbound carried an empty idempotency_key, so its resend after the forced drop \
                 cannot be recognised; every Inbound needs a stable, unique key",
            );
        } else {
            s.seen_idempotency_keys.insert(key);
        }
        return true;
    }

    // Check 4. The forced-drop message's own resend is expected exactly once; any other repeat is a
    // violation. A fresh key proves nothing about dedup, so it never passes the check.
    if !key.is_empty() && s.forced_drop_key.as_deref() == Some(key.as_str()) {
        s.forced_drop_resends += 1;
        if s.forced_drop_resends == 1 {
            s.report.pass(IDEMPOTENCY_DEDUP);
        } else {
            s.report.fail(
                IDEMPOTENCY_DEDUP,
                format!(
                    "idempotency_key={key:?} (the message cut off by the forced drop) reached the harness {} times; \
                     it must be resent exactly once",
                    s.forced_drop_resends
                ),
            );
        }
    } else {
        s.fresh_messages += 1;
        if !key.is_empty() && !s.seen_idempotency_keys.insert(key.clone()) {
            s.report.fail(
                IDEMPOTENCY_DEDUP,
                format!(
                    "idempotency_key={key:?} produced a second Inbound with no intervening \
                     forced disconnect for that key"
                ),
            );
        }
    }
    false
}

/// What a check that was never decided needs, so the adapter author (or test) knows what to do.
pub fn needs_message(check: &str, scheme: Scheme, max_bytes: u32, registered: bool) -> String {
    let n = match check {
        REGISTER_FIRST => "needs: your adapter to connect to this harness (KUBECLAW_COORDINATOR_ADDR) and send Register as the first frame of the stream".to_string(),
        NATIVE_IDENTITY => "needs: at least one Inbound from your adapter; send a message through it".to_string(),
        FEATURE_NEGOTIATION | ATTACHMENTS_NEGOTIATION | CONSULTED_LINKS_NEGOTIATION => {
            "needs: a message after the forced drop: the FIRST message you send is cut off on purpose, so send a second one (or let the first be resent) and keep the stream open to receive the reply".to_string()
        }
        IDEMPOTENCY_DEDUP => "needs: send a first message (it is cut off mid-turn on purpose), then your adapter must reconnect, re-Register and resend that same message with the same idempotency_key exactly once".to_string(),
        RECONNECT_AFTER_DROP => format!(
            "needs: send a first message (it triggers the forced drop), then your adapter must reconnect and send Register again with the same instance_id within {RECONNECT_TIMEOUT:?}"
        ),
        MAX_MESSAGE_BYTES => {
            if registered && max_bytes == 0 {
                "needs: a declared limit: Register.features.max_message_bytes is 0, so there is nothing to test; declare your real limit".to_string()
            } else {
                "needs: an oversize message (longer than your declared max_message_bytes) offered to your adapter; a conformant adapter refuses it, so this harness can only decide the check when its trigger sends one (TriggerStep::Oversize) and none arrives; the CLI cannot, so this stays undecided there".to_string()
            }
        }
        SCHEME_SIGNED_PAYLOAD | SCHEME_SIGNED_REQUEST | SCHEME_MATRIX_EVENT => format!(
            "needs: at least one Inbound from your {} adapter, carrying its verification material",
            scheme.as_str()
        ),
        other => format!("needs: evidence for {other}"),
    };
    n
}

/// Passes `max_message_bytes_respected` once an oversize message was offered and (the grace having
/// elapsed) none arrived; an arrival earlier already failed it, and a later one still will.
fn decide_oversize(s: &mut SessionState) {
    if s.oversize_offered && s.max_bytes > 0 && !s.report.is_decided(MAX_MESSAGE_BYTES) {
        s.report.pass(MAX_MESSAGE_BYTES);
    }
}

/// Produces the final report from what the session observed: decides the checks that are decided by
/// the ABSENCE of an event (resend, reconnect), computes the advisories, and lists the rest as
/// undecided with a `needs:` message.
fn finalize(s: &SessionState) -> ConformanceReport {
    let mut report = s.report.clone();

    // Reconnect: the forced drop happened, a re-Register never came within the budget.
    if s.forced_drop_done
        && !report.is_decided(RECONNECT_AFTER_DROP)
        && s.forced_drop_at
            .is_some_and(|t| t.elapsed() > RECONNECT_TIMEOUT)
    {
        report.fail(
            RECONNECT_AFTER_DROP,
            format!(
                "the adapter did not re-register within {RECONNECT_TIMEOUT:?} of the forced drop"
            ),
        );
    }
    // Dedup: the cut-off message must come back, with its key, exactly once.
    if s.forced_drop_done && s.forced_drop_resends == 0 && !report.is_decided(IDEMPOTENCY_DEDUP) {
        report.fail(
            IDEMPOTENCY_DEDUP,
            format!(
                "the forced-drop message (idempotency_key={:?}) was never resent after the reconnect; an adapter replays its \
                 unacknowledged messages with the same keys (docs/channel-adapter-guide.md section 9)",
                s.forced_drop_key.as_deref().unwrap_or("")
            ),
        );
    }
    // Max bytes: pass only once an oversize message was offered and none arrived.
    if s.oversize_offered && s.max_bytes > 0 && !report.is_decided(MAX_MESSAGE_BYTES) {
        report.pass(MAX_MESSAGE_BYTES);
    }

    let (g7_passed, g7_warns) = g7_verdicts(&s.g7, s.scheme);
    for p in g7_passed {
        report.pass(p);
    }
    for (c, d) in g7_warns {
        report.warn(c, d);
    }
    let (r_passed, r_warns) = retraction_verdicts(&s.retractions);
    for p in r_passed {
        report.pass(p);
    }
    for (c, d) in r_warns {
        report.warn(c, d);
    }
    for check in required_checks(s.scheme) {
        if !report.is_decided(check) {
            report.undecided.push(Finding {
                check: check.to_string(),
                detail: needs_message(check, s.scheme, s.max_bytes, s.registrations > 0),
            });
        }
    }
    report
}

/// Replies per the harness's rules and returns `true` if this connection must now be force-dropped.
async fn handle_inbound(
    state: &Shared,
    tx: &mpsc::Sender<Result<CoordinatorMsg, Status>>,
    inb: Inbound,
    streaming: bool,
    declared: &Features,
) -> bool {
    // G5a: a control Inbound is not a user message: the message checks (size, idempotency,
    // feature-negotiated reply) do not apply to it. Decide its own optional check and
    // reply like a coordinator with nothing to cancel.
    if inb.control != 0 {
        observe_control(&mut state.lock().unwrap(), &inb);
        let is_approval = inb.control == Control::Approve as i32 || inb.control == Control::Deny as i32;
        let (code, message) = if is_approval {
            ("no_pending_approval", "No pending approval matches that code.")
        } else {
            ("nothing_to_cancel", "there is nothing to cancel")
        };
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundStart(reply_start(
                &turn_id, &inb,
            )))))
            .await;
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
                turn_id,
                text: String::new(),
                attachments: vec![],
                error: Some(WireError {
                    code: code.to_string(),
                    message: message.to_string(),
                }),
                consulted_links: vec![],
                conversation_ref: inb.conversation_ref.clone(),
                tool_failures: Vec::new(),
                inbound_consumed_secret: false,
            }))))
            .await;
        return false;
    }

    let force_drop = observe_message(&mut state.lock().unwrap(), &inb);
    if force_drop {
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundStart(reply_start(
                "conformance-forced-drop",
                &inb,
            )))))
            .await;
        return true;
    }

    // The resend of the message cut off by the forced drop: the real coordinator already recorded that
    // key (the original turn is running or done), so it answers the duplicate pair -- Start bound to the
    // key (origin REPLY), then End `duplicate_delivery` -- and never replies twice. An adapter must not
    // render that End as the reply (guide section 3); it must keep waiting for the original turn's reply.
    let is_forced_drop_resend = {
        let s = state.lock().unwrap();
        !inb.idempotency_key.is_empty()
            && s.forced_drop_key.as_deref() == Some(inb.idempotency_key.as_str())
    };
    if is_forced_drop_resend {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundStart(reply_start(
                &turn_id, &inb,
            )))))
            .await;
        let _ = tx
            .send(Ok(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
                turn_id,
                text: String::new(),
                attachments: vec![],
                error: Some(WireError {
                    code: "duplicate_delivery".to_string(),
                    message: "duplicate delivery ignored".to_string(),
                }),
                tool_failures: Vec::new(),
                consulted_links: vec![],
                conversation_ref: inb.conversation_ref.clone(),
                inbound_consumed_secret: false,
            }))))
            .await;
        return false;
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
    // that), and bound to the Inbound by its idempotency_key.
    ok &= tx
        .send(Ok(wrap(CoordinatorPayload::OutboundStart(reply_start(
            &turn_id, &inb,
        )))))
        .await
        .is_ok();
    // Live-only, like the real coordinator's frame: one per reply, only to an adapter that declared `approvals`.
    if let Some(req) = approval_request_for(declared, &turn_id, &inb) {
        ok &= tx
            .send(Ok(wrap(CoordinatorPayload::ApprovalRequest(req))))
            .await
            .is_ok();
    }
    // Live-only, like the real coordinator's frames: only to an adapter that declared `tool_activity`.
    let activity = tool_activity_for(declared, &turn_id, &inb);
    let activity_declared = !activity.is_empty();
    for ev in activity {
        ok &= tx
            .send(Ok(wrap(CoordinatorPayload::ToolActivityEvent(ev))))
            .await
            .is_ok();
    }
    let thinking = thinking_for(declared, &turn_id, &inb);
    let thinking_declared = !thinking.is_empty();
    for ev in thinking {
        ok &= tx
            .send(Ok(wrap(CoordinatorPayload::ThinkingDelta(ev))))
            .await
            .is_ok();
    }
    if streaming && reply_has_chunks(declared) {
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
            conversation_ref: inb.conversation_ref.clone(),
            tool_failures: tool_failures_for(declared),
            inbound_consumed_secret: false,
        }))))
        .await
        .is_ok();

    let mut s = state.lock().unwrap();
    if ok {
        s.report.pass(FEATURE_NEGOTIATION);
        s.report.pass(ATTACHMENTS_NEGOTIATION);
        s.report.pass(CONSULTED_LINKS_NEGOTIATION);
    } else {
        for check in [
            FEATURE_NEGOTIATION,
            ATTACHMENTS_NEGOTIATION,
            CONSULTED_LINKS_NEGOTIATION,
        ] {
            s.report.fail(
                check,
                "the coordinator->channel stream closed while delivering the reply",
            );
        }
    }
    if activity_declared {
        if ok {
            s.report.pass(TOOL_ACTIVITY_NEGOTIATION);
        } else {
            s.report.warn(
                TOOL_ACTIVITY_NEGOTIATION,
                "the coordinator->channel stream closed while delivering ToolActivityEvent frames and the reply that followed them",
            );
        }
    }
    if thinking_declared {
        if ok {
            s.report.pass(THINKING_NEGOTIATION);
        } else {
            s.report.warn(
                THINKING_NEGOTIATION,
                "the coordinator->channel stream closed while delivering ThinkingDelta frames and the reply that followed them",
            );
        }
    }
    if declares_end_only_reply(declared) {
        if ok {
            s.report.pass(REPLY_MODE_NEGOTIATION);
        } else {
            s.report.warn(
                REPLY_MODE_NEGOTIATION,
                "the coordinator->channel stream closed while delivering a reply that was an OutboundEnd with no chunks",
            );
        }
    }
    if declared.tool_events {
        if ok {
            s.report.pass(TOOL_EVENTS_NEGOTIATION);
        } else {
            s.report.warn(
                TOOL_EVENTS_NEGOTIATION,
                "the coordinator->channel stream closed while delivering a reply that carried tool_failures",
            );
        }
    }
    false
}

/// Polls `pred` against the session state until it holds or `timeout` passes.
async fn wait_for(state: &Shared, timeout: Duration, pred: impl Fn(&SessionState) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred(&state.lock().unwrap()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Walks the adapter through the run: first message (cut off), reconnect, resend, second message,
/// oversize offer. Every wait is bounded; whatever it cannot get stays undecided in the report.
async fn drive(state: Shared, trigger: Trigger, pacing: Pacing) {
    drive_steps(&state, trigger, pacing).await;
    state.lock().unwrap().driver_done_at = Some(Instant::now());
}

async fn drive_steps(state: &Shared, mut trigger: Trigger, pacing: Pacing) {
    if !wait_for(state, pacing.session, |s| s.registrations >= 1).await {
        return;
    }
    trigger(TriggerStep::FirstMessage).await;
    if !wait_for(state, pacing.step_grace, |s| s.forced_drop_done).await {
        return; // the adapter never sent it: the report says what it needs
    }
    if !wait_for(state, RECONNECT_TIMEOUT + Duration::from_millis(500), |s| {
        s.registrations >= 2
    })
    .await
    {
        state.lock().unwrap().abandon = true; // nothing else can be exercised without a session
        return;
    }
    if !wait_for(state, pacing.step_grace, |s| s.forced_drop_resends >= 1).await {
        trigger(TriggerStep::ResendForcedDrop).await;
        wait_for(state, pacing.step_grace, |s| s.forced_drop_resends >= 1).await;
    }
    trigger(TriggerStep::SecondMessage).await;
    wait_for(state, pacing.step_grace, |s| s.fresh_messages >= 1).await;
    let max = state.lock().unwrap().max_bytes;
    if max > 0
        && trigger(TriggerStep::Oversize {
            min_bytes: max as usize + 1,
        })
        .await
    {
        state.lock().unwrap().oversize_offered = true;
        tokio::time::sleep(OVERSIZE_GRACE).await;
        // The grace has elapsed with no oversize Inbound: decide now, so the run can end early.
        decide_oversize(&mut state.lock().unwrap());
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

/// Starts a fake coordinator on an already-bound listener, with no trigger (the adapter sends its own
/// messages) and the `none` scheme. A thin wrapper over [`run_channel_suite_with`]'s engine.
pub async fn run_channel_suite_on(listener: tokio::net::TcpListener) -> Result<ConformanceReport> {
    run_inner(listener, Scheme::None, None, Pacing::AUTOMATED).await
}

/// The preferred entry point: runs the suite for `scheme` on an already-bound listener and calls
/// `trigger` whenever it needs the adapter to send something (see [`TriggerStep`]; as many times as
/// needed). Returns as soon as every check is decided, not after a fixed window.
///
/// Takes ownership of the listener rather than a `SocketAddr` to bind itself: the listener is never
/// closed and rebound by a discovered port number, so there is no window for a concurrently running
/// suite to steal the port.
///
/// A harness that cannot determine an answer must not report success: a check the run never had the
/// evidence for is listed in `ConformanceReport::undecided` with a `needs: ...` message, and the
/// ones that are decided by an event NOT happening (the resend, the reconnect) fail instead.
pub async fn run_channel_suite_with<F, Fut>(
    listener: tokio::net::TcpListener,
    scheme: Scheme,
    mut trigger: F,
) -> Result<ConformanceReport>
where
    F: FnMut(TriggerStep) -> Fut + Send + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    let boxed: Trigger = Box::new(move |step| Box::pin(trigger(step)));
    run_inner(listener, scheme, Some(boxed), Pacing::AUTOMATED).await
}

/// The CLI's entry point: like [`run_channel_suite_with`] but paced for a person (or a slow script) who
/// sends the messages: longer waits, and a 2-minute overall bound.
pub async fn run_channel_suite_interactive<F, Fut>(
    listener: tokio::net::TcpListener,
    scheme: Scheme,
    mut trigger: F,
) -> Result<ConformanceReport>
where
    F: FnMut(TriggerStep) -> Fut + Send + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    let boxed: Trigger = Box::new(move |step| Box::pin(trigger(step)));
    run_inner(listener, scheme, Some(boxed), Pacing::INTERACTIVE).await
}

async fn run_inner(
    listener: tokio::net::TcpListener,
    scheme: Scheme,
    trigger: Option<Trigger>,
    pacing: Pacing,
) -> Result<ConformanceReport> {
    listener
        .local_addr()
        .context("bound listener has no local addr")?;
    let state = Arc::new(Mutex::new(SessionState {
        scheme,
        ..Default::default()
    }));
    let svc = FakeCoordinator {
        state: state.clone(),
    };

    let server = tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let has_driver = trigger.is_some();
    let driver = trigger.map(|t| tokio::spawn(drive(state.clone(), t, pacing)));

    let start = Instant::now();
    let mut decided_since: Option<Instant> = None;
    loop {
        tokio::time::sleep(POLL).await;
        let s = state.lock().unwrap();
        if s.abandon || start.elapsed() >= pacing.session {
            break;
        }
        // Everything decided: linger briefly to catch a late duplicate of the resent message.
        if all_decided(&s) {
            if decided_since.get_or_insert_with(Instant::now).elapsed() >= DUPLICATE_SETTLE {
                break;
            }
        } else {
            decided_since = None;
        }
        // The driver has nothing more to ask for; give stragglers `settle` and finish.
        if has_driver
            && s.driver_done_at
                .is_some_and(|t| t.elapsed() >= pacing.settle)
        {
            break;
        }
    }
    server.abort();
    if let Some(d) = driver {
        d.abort();
    }
    let s = state.lock().unwrap();
    Ok(finalize(&s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;

    fn msg(key: &str) -> Inbound {
        Inbound {
            conversation_ref: "C".into(),
            native_identity: "U1".into(),
            text: "hi".into(),
            idempotency_key: key.into(),
            conversation_kind: 1,
            ..Default::default()
        }
    }

    fn state(scheme: Scheme) -> SessionState {
        SessionState {
            scheme,
            registrations: 1,
            max_bytes: 100,
            ..Default::default()
        }
    }

    fn passed(r: &ConformanceReport, c: &str) -> bool {
        r.passed.iter().any(|p| p == c)
    }
    fn failed(r: &ConformanceReport, c: &str) -> bool {
        r.failed.iter().any(|f| f.check == c)
    }
    fn undecided<'a>(r: &'a ConformanceReport, c: &str) -> Option<&'a Finding> {
        r.undecided.iter().find(|f| f.check == c)
    }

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
        let (passed, warns) = g7_verdicts(&good, Scheme::None);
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
        let (passed, warns) = g7_verdicts(&sloppy, Scheme::AdapterAttested);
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
        assert_eq!(
            g7_verdicts(&G7Evidence::default(), Scheme::None),
            (vec![], vec![])
        );
        let mixed = G7Evidence {
            inbounds: 4,
            phone_like: 0,
            with_fingerprint: 1,
            kind_unspecified: 1,
        };
        let (passed, warns) = g7_verdicts(&mixed, Scheme::None);
        assert!(
            passed.contains(&ATTESTED_FINGERPRINT)
                && warns.iter().any(|w| w.0 == CONVERSATION_KIND_SET)
        );
    }

    #[test]
    fn the_fingerprint_advisory_is_suppressed_on_strong_schemes_and_kept_on_weak_ones() {
        let no_fingerprint = G7Evidence {
            inbounds: 2,
            phone_like: 0,
            with_fingerprint: 0,
            kind_unspecified: 0,
        };
        for scheme in [Scheme::OidcJwt, Scheme::SignedWebhook, Scheme::MatrixEvent] {
            let (passed, warns) = g7_verdicts(&no_fingerprint, scheme);
            assert!(
                !warns.iter().any(|w| w.0 == ATTESTED_FINGERPRINT)
                    && !passed.contains(&ATTESTED_FINGERPRINT),
                "{scheme:?} ignores attested_fingerprint, so neither a warning nor a pass"
            );
        }
        for scheme in [Scheme::None, Scheme::AdapterAttested] {
            let (_, warns) = g7_verdicts(&no_fingerprint, scheme);
            assert!(
                warns.iter().any(|w| w.0 == ATTESTED_FINGERPRINT),
                "{scheme:?}"
            );
        }
    }

    #[test]
    fn retraction_is_well_formed_warns_on_an_empty_id_and_on_an_undeclared_feature() {
        // no frames: decides nothing (an adapter that never retracts is never touched)
        assert_eq!(retraction_verdicts(&RetractionEvidence::default()), (vec![], vec![]));
        let ok = RetractionEvidence { frames: 2, empty_id: 0, undeclared: 0 };
        assert_eq!(retraction_verdicts(&ok), (vec![RETRACTION_WELL_FORMED], vec![]));
        let empty = RetractionEvidence { frames: 2, empty_id: 1, undeclared: 0 };
        let (passed, warns) = retraction_verdicts(&empty);
        assert!(passed.is_empty());
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].0, RETRACTION_WELL_FORMED);
        assert!(warns[0].1.contains("empty native_message_id"), "{warns:?}");
        let undeclared = RetractionEvidence { frames: 1, empty_id: 0, undeclared: 1 };
        let (_, warns) = retraction_verdicts(&undeclared);
        assert!(warns[0].1.contains("Features.retractions"), "{warns:?}");
        // both problems: one warning naming both
        let both = RetractionEvidence { frames: 2, empty_id: 1, undeclared: 2 };
        let (_, warns) = retraction_verdicts(&both);
        assert_eq!(warns.len(), 1);
        assert!(warns[0].1.contains("empty native_message_id") && warns[0].1.contains("Features.retractions"));
    }

    #[test]
    fn the_retraction_advisory_is_optional_and_never_a_required_check() {
        assert_eq!(RETRACTION_WELL_FORMED, "retraction_is_well_formed");
        assert!(!ALL_CHECKS.contains(&RETRACTION_WELL_FORMED));
        let evidence = |e: RetractionEvidence| {
            let mut r = ConformanceReport::default();
            let (p, w) = retraction_verdicts(&e);
            for c in p { r.pass(c); }
            for (c, d) in w { r.warn(c, d); }
            r
        };
        let r = evidence(RetractionEvidence { frames: 1, empty_id: 1, undeclared: 1 });
        assert!(r.failed.is_empty() && r.undecided.is_empty() && r.warnings.len() == 1, "warn, never fail");
    }

    #[test]
    fn record_retraction_counts_frames_empty_ids_and_undeclared_use() {
        let mut e = RetractionEvidence::default();
        let declared = Features { retractions: true, ..Default::default() };
        let undeclared = Features::default();
        let frame = |id: &str| MessageRetracted { conversation_ref: "c".into(), native_message_id: id.into() };
        record_retraction(&mut e, &frame("m"), &declared);
        record_retraction(&mut e, &frame(""), &declared);
        record_retraction(&mut e, &frame("m"), &undeclared);
        assert_eq!(e, RetractionEvidence { frames: 3, empty_id: 1, undeclared: 1 });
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

    #[test]
    fn schemes_parse_from_their_cli_names_and_reject_anything_else() {
        for s in [
            Scheme::None,
            Scheme::AdapterAttested,
            Scheme::OidcJwt,
            Scheme::SignedWebhook,
            Scheme::MatrixEvent,
        ] {
            assert_eq!(s.as_str().parse::<Scheme>(), Ok(s));
        }
        assert!("oidc".parse::<Scheme>().is_err());
        assert_eq!(Scheme::default(), Scheme::None);
    }

    #[test]
    fn the_oidc_jwt_scheme_check_fails_without_a_signed_payload_and_passes_with_one() {
        let mut s = state(Scheme::OidcJwt);
        observe_message(&mut s, &msg("k0")); // no signed_payload
        assert!(failed(&s.report, SCHEME_SIGNED_PAYLOAD));
        assert!(finalize(&s)
            .failed
            .iter()
            .any(|f| f.detail.contains("signed_payload")));

        let mut s = state(Scheme::OidcJwt);
        observe_message(
            &mut s,
            &Inbound {
                signed_payload: b"eyJ.token".to_vec(),
                ..msg("k0")
            },
        );
        assert!(passed(&s.report, SCHEME_SIGNED_PAYLOAD));
        // ...and one unsigned Inbound later still fails it for good.
        observe_message(&mut s, &msg("k1"));
        assert!(failed(&s.report, SCHEME_SIGNED_PAYLOAD));
        assert!(!passed(&s.report, SCHEME_SIGNED_PAYLOAD));
    }

    #[test]
    fn the_signed_webhook_and_matrix_event_scheme_checks_apply_their_own_rule() {
        let signed = Inbound {
            signed_request: Some(Default::default()),
            ..msg("k")
        };
        assert!(scheme_violation(Scheme::SignedWebhook, &msg("k")).is_some());
        assert!(scheme_violation(Scheme::SignedWebhook, &signed).is_none());
        let event = Inbound {
            signed_payload: b"$event:example.org".to_vec(),
            ..msg("k")
        };
        assert!(scheme_violation(Scheme::MatrixEvent, &msg("k")).is_some());
        assert!(scheme_violation(Scheme::MatrixEvent, &event).is_none());
        assert!(scheme_violation(
            Scheme::MatrixEvent,
            &Inbound {
                signed_payload: vec![0xff, 0xfe],
                ..msg("k")
            }
        )
        .is_some());
        // The weak schemes have no scheme check at all.
        assert!(scheme_violation(Scheme::None, &msg("k")).is_none());
        assert!(scheme_violation(Scheme::AdapterAttested, &msg("k")).is_none());
        assert!(required_checks(Scheme::OidcJwt).contains(&SCHEME_SIGNED_PAYLOAD));
        assert!(!required_checks(Scheme::None).contains(&SCHEME_SIGNED_PAYLOAD));
    }

    #[test]
    fn the_required_set_is_eight_checks_and_no_longer_includes_the_harness_self_check() {
        assert_eq!(ALL_CHECKS.len(), 8);
        assert!(!ALL_CHECKS.contains(&"missing_credential_rejected"));
        assert_eq!(required_checks(Scheme::None).len(), 8);
        assert_eq!(required_checks(Scheme::MatrixEvent).len(), 9);
    }

    #[test]
    fn dedup_fails_when_the_forced_drop_message_is_never_resent() {
        let mut s = state(Scheme::None);
        assert!(
            observe_message(&mut s, &msg("first")),
            "first message is cut off"
        );
        // A fresh key is NOT evidence of dedup (it used to pass the check vacuously).
        assert!(!observe_message(&mut s, &msg("second")));
        assert!(!passed(&s.report, IDEMPOTENCY_DEDUP));
        let r = finalize(&s);
        let f = r
            .failed
            .iter()
            .find(|f| f.check == IDEMPOTENCY_DEDUP)
            .expect("dedup must fail");
        assert!(f.detail.contains("never resent") && f.detail.contains("first"));
    }

    #[test]
    fn dedup_passes_only_when_the_forced_drop_key_is_resent_exactly_once() {
        let mut s = state(Scheme::None);
        observe_message(&mut s, &msg("first"));
        observe_message(&mut s, &msg("first"));
        assert!(passed(&finalize(&s), IDEMPOTENCY_DEDUP));
        // A second resend is a duplicate delivery and flips it to a failure.
        observe_message(&mut s, &msg("first"));
        let r = finalize(&s);
        assert!(failed(&r, IDEMPOTENCY_DEDUP) && !passed(&r, IDEMPOTENCY_DEDUP));
        // A repeated fresh key fails too.
        let mut s = state(Scheme::None);
        observe_message(&mut s, &msg("first"));
        observe_message(&mut s, &msg("first"));
        observe_message(&mut s, &msg("b"));
        observe_message(&mut s, &msg("b"));
        assert!(failed(&finalize(&s), IDEMPOTENCY_DEDUP));
        // No message at all: undecided, with a needs message, not failed.
        let r = finalize(&state(Scheme::None));
        let u = undecided(&r, IDEMPOTENCY_DEDUP).expect("undecided");
        assert!(u.detail.starts_with("needs:") && u.detail.contains("idempotency_key"));
        assert!(!failed(&r, IDEMPOTENCY_DEDUP));
    }

    #[test]
    fn max_message_bytes_is_undecided_with_a_zero_limit_or_no_oversize_evidence() {
        // Limit 0: nothing to test, whatever arrives.
        let mut s = state(Scheme::None);
        s.max_bytes = 0;
        observe_message(&mut s, &msg("a"));
        let r = finalize(&s);
        let u = undecided(&r, MAX_MESSAGE_BYTES).expect("undecided at limit 0");
        assert!(u.detail.starts_with("needs:") && u.detail.contains("max_message_bytes is 0"));
        assert!(!passed(&r, MAX_MESSAGE_BYTES));

        // A limit but an oversize message never offered: still undecided (no longer a vacuous pass).
        let mut s = state(Scheme::None);
        observe_message(&mut s, &msg("a"));
        let r = finalize(&s);
        let u = undecided(&r, MAX_MESSAGE_BYTES).expect("undecided without oversize evidence");
        assert!(u.detail.contains("oversize"));

        // Offered and nothing over the limit arrived: pass.
        let mut s = state(Scheme::None);
        observe_message(&mut s, &msg("a"));
        s.oversize_offered = true;
        assert!(passed(&finalize(&s), MAX_MESSAGE_BYTES));

        // An oversize Inbound arriving: fail.
        let mut s = state(Scheme::None);
        s.oversize_offered = true;
        observe_message(
            &mut s,
            &Inbound {
                text: "x".repeat(101),
                ..msg("a")
            },
        );
        assert!(failed(&finalize(&s), MAX_MESSAGE_BYTES));
    }

    #[test]
    fn every_undecided_check_names_what_it_needs() {
        let r = finalize(&SessionState {
            scheme: Scheme::MatrixEvent,
            ..Default::default()
        });
        assert_eq!(
            r.undecided.len(),
            required_checks(Scheme::MatrixEvent).len()
        );
        for f in &r.undecided {
            assert!(f.detail.starts_with("needs: "), "{f:?}");
        }
        let details: HashSet<_> = r.undecided.iter().map(|f| f.detail.as_str()).collect();
        assert!(
            details.len() >= 6,
            "messages are specific, not one shared text: {details:?}"
        );
        assert!(!r.is_conformant());
    }

    #[test]
    fn the_run_is_finished_as_soon_as_every_required_check_is_decided() {
        let mut s = state(Scheme::None);
        assert!(!all_decided(&s));
        s.report.pass(REGISTER_FIRST);
        observe_message(&mut s, &msg("first"));
        observe_message(&mut s, &msg("first"));
        s.report.pass(FEATURE_NEGOTIATION);
        s.report.pass(ATTACHMENTS_NEGOTIATION);
        s.report.pass(CONSULTED_LINKS_NEGOTIATION);
        s.report.pass(RECONNECT_AFTER_DROP);
        assert!(!all_decided(&s), "max_message_bytes is still open");
        // The driver's own step decides it once the oversize grace has elapsed.
        s.oversize_offered = true;
        decide_oversize(&mut s);
        assert!(passed(&s.report, MAX_MESSAGE_BYTES));
        assert!(all_decided(&s));
        // A scheme check joins the set for its scheme.
        s.scheme = Scheme::OidcJwt;
        assert!(!all_decided(&s));
    }

    #[test]
    fn a_missing_reconnect_fails_only_after_the_budget_elapses() {
        let mut s = state(Scheme::None);
        observe_message(&mut s, &msg("first"));
        assert!(!failed(&finalize(&s), RECONNECT_AFTER_DROP));
        s.forced_drop_at = Some(Instant::now() - RECONNECT_TIMEOUT - Duration::from_millis(1));
        assert!(failed(&finalize(&s), RECONNECT_AFTER_DROP));
    }

    #[test]
    fn the_registered_frame_carries_the_scheme_and_the_declared_features() {
        let f = Features {
            streaming: true,
            ..Default::default()
        };
        let Some(CoordinatorPayload::Registered(r)) =
            registered_frame("inst", Scheme::OidcJwt, f.clone()).payload
        else {
            panic!("not a Registered frame");
        };
        assert_eq!(r.instance_id, "inst");
        assert_eq!(r.verification, "oidc_jwt");
        assert_eq!(r.effective_features, Some(f));
        assert_eq!(r.config_json, "{}");
        assert!(r.limits.is_some());
    }

    #[test]
    fn replies_are_bound_to_the_inbound_by_its_idempotency_key() {
        let inb = Inbound {
            native_message_id: "$ev".into(),
            ..msg("key-1")
        };
        let s = reply_start("t", &inb);
        assert_eq!(s.idempotency_key, "key-1");
        assert_eq!(s.native_message_id, "$ev");
        assert_eq!(s.origin, OutboundOrigin::OriginReply as i32);
    }

    /// The harness's own credential gate (spec §3.3), formerly reported as the
    /// `missing_credential_rejected` check even though it exercised this listener, not the adapter.
    #[tokio::test]
    async fn the_harness_itself_rejects_a_session_with_no_credential_metadata() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let svc = FakeCoordinator {
            state: Arc::new(Mutex::new(SessionState::default())),
        };
        let server = tokio::spawn(
            Server::builder()
                .add_service(ChannelServiceServer::new(svc))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (_tx, rx) = mpsc::channel::<ChannelMsg>(1);
        let err = client
            .session(ReceiverStream::new(rx))
            .await
            .expect_err("no credential must be refused");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // Positive control: with the metadata the stream opens.
        let (_tx2, rx2) = mpsc::channel::<ChannelMsg>(1);
        let mut req = Request::new(ReceiverStream::new(rx2));
        req.metadata_mut()
            .insert("x-kubeclaw-channel-credential", "c".parse().unwrap());
        assert!(client.session(req).await.is_ok());
        server.abort();
    }

    /// A scripted adapter over real gRPC: the whole engine (driver, early return, Registered, resend
    /// fallback) without a reference adapter process.
    #[tokio::test]
    async fn a_scripted_conforming_adapter_is_decided_quickly_through_the_trigger_api() {
        use kubeclaw_proto::channel::{channel_msg, Register};
        use tokio::sync::mpsc::unbounded_channel;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, mut cmd_rx) = unbounded_channel::<TriggerStep>();
        let suite = tokio::spawn(run_channel_suite_with(
            listener,
            Scheme::OidcJwt,
            move |step| {
                let _ = cmd_tx.send(step);
                async { false }
            },
        ));
        let adapter = tokio::spawn(async move {
            let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
                .await
                .unwrap();
            let mut seen_start = false;
            let mut pending: Vec<Inbound> = vec![];
            loop {
                let (tx, rx) = mpsc::channel::<ChannelMsg>(8);
                let reg = |tx: &mpsc::Sender<ChannelMsg>| {
                    let tx = tx.clone();
                    async move {
                        tx.send(ChannelMsg {
                            payload: Some(channel_msg::Payload::Register(Register {
                                instance_id: "i".into(),
                                channel_type: "t".into(),
                                version: "0".into(),
                                features: Some(Features {
                                    max_message_bytes: 0,
                                    ..Default::default()
                                }),
                            })),
                        })
                        .await
                        .unwrap();
                    }
                };
                reg(&tx).await;
                let mut req = Request::new(ReceiverStream::new(rx));
                req.metadata_mut()
                    .insert("x-kubeclaw-channel-credential", "c".parse().unwrap());
                let mut out = client.session(req).await.unwrap().into_inner();
                // Registered comes first.
                let first = out.message().await.unwrap().unwrap();
                assert!(matches!(
                    first.payload,
                    Some(CoordinatorPayload::Registered(_))
                ));
                for inb in pending.drain(..) {
                    tx.send(ChannelMsg {
                        payload: Some(channel_msg::Payload::Inbound(inb)),
                    })
                    .await
                    .unwrap();
                }
                let mk = |k: &str| Inbound {
                    signed_payload: b"jwt".to_vec(),
                    ..msg(k)
                };
                loop {
                    tokio::select! {
                        step = cmd_rx.recv() => {
                            let Some(step) = step else { return };
                            let k = match step {
                                TriggerStep::FirstMessage | TriggerStep::ResendForcedDrop => "k1",
                                TriggerStep::SecondMessage => "k2",
                                TriggerStep::Oversize { .. } => continue,
                            };
                            tx.send(ChannelMsg { payload: Some(channel_msg::Payload::Inbound(mk(k))) }).await.ok();
                        }
                        m = out.message() => {
                            match m {
                                Ok(Some(f)) => {
                                    if let Some(CoordinatorPayload::OutboundStart(s)) = f.payload {
                                        assert!(!s.idempotency_key.is_empty());
                                        seen_start = true;
                                    }
                                }
                                _ => {
                                    // dropped mid-turn: reconnect and replay the unacknowledged message.
                                    if seen_start { pending.push(mk("k1")); }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
        let started = Instant::now();
        let report = suite.await.unwrap().unwrap();
        adapter.abort();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "must not run the old fixed 30s window: {:?}",
            started.elapsed()
        );
        for c in [
            REGISTER_FIRST,
            NATIVE_IDENTITY,
            FEATURE_NEGOTIATION,
            IDEMPOTENCY_DEDUP,
            RECONNECT_AFTER_DROP,
            SCHEME_SIGNED_PAYLOAD,
        ] {
            assert!(passed(&report, c), "{c}: {report:#?}");
        }
        assert!(report.failed.is_empty(), "{report:#?}");
        // limit 0 declared: max bytes is undecided, with its reason.
        assert!(
            undecided(&report, MAX_MESSAGE_BYTES).is_some(),
            "{report:#?}"
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|w| w.check == ATTESTED_FINGERPRINT),
            "no fingerprint advisory under oidc_jwt: {report:#?}"
        );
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
    fn the_check_names_are_stable() {
        assert_eq!(ATTACHMENTS_NEGOTIATION, "attachments_feature_honoured");
        assert_eq!(
            CONSULTED_LINKS_NEGOTIATION,
            "consulted_links_feature_honoured"
        );
    }

    #[test]
    fn the_harness_sends_an_approval_request_only_to_an_adapter_that_declared_approvals() {
        let inb = Inbound { conversation_ref: "c".into(), ..Default::default() };
        assert!(approval_request_for(&Features::default(), "t", &inb).is_none());
        let r = approval_request_for(&Features { approvals: true, ..Default::default() }, "t-1", &inb).unwrap();
        let a = r.approval.unwrap();
        assert_eq!((a.id.as_str(), a.turn_id.as_str(), a.conversation_ref.as_str()), (HARNESS_APPROVAL_ID, "t-1", "c"));
        assert_eq!(a.arguments_sha256, HARNESS_APPROVAL_SHA256);
        assert!(!r.prompt_text.is_empty());
        assert_eq!(APPROVAL_CONTROL, "approval_control_wellformed");
    }

    #[test]
    fn an_approval_control_is_wellformed_only_with_an_id_a_lowercase_hex_digest_and_no_attachments() {
        let ok = Inbound {
            control: Control::Approve as i32,
            approval_id: "ap".into(),
            arguments_sha256: HARNESS_APPROVAL_SHA256.into(),
            ..Default::default()
        };
        assert!(approval_control_is_wellformed(&ok));
        assert!(approval_control_is_wellformed(&Inbound { control: Control::Deny as i32, ..ok.clone() }));
        assert!(!approval_control_is_wellformed(&Inbound { control: Control::Cancel as i32, ..ok.clone() }));
        assert!(!approval_control_is_wellformed(&Inbound { approval_id: String::new(), ..ok.clone() }));
        assert!(!approval_control_is_wellformed(&Inbound { arguments_sha256: "ab".into(), ..ok.clone() }));
        assert!(!approval_control_is_wellformed(&Inbound {
            arguments_sha256: HARNESS_APPROVAL_SHA256.to_uppercase(),
            ..ok.clone()
        }));
        assert!(!approval_control_is_wellformed(&Inbound {
            attachments: vec![Default::default()],
            ..ok
        }));
    }

    #[test]
    fn the_approval_fixture_digest_is_the_sha256_of_the_fixture_arguments() {
        use sha2::{Digest, Sha256};
        let hex: String = Sha256::digest(HARNESS_APPROVAL_ARGUMENTS.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, HARNESS_APPROVAL_SHA256);
    }

    #[tokio::test]
    async fn an_approval_control_is_judged_and_answered_with_no_pending_approval() {
        for (control, ok) in [(Control::Approve as i32, true), (Control::Deny as i32, true), (Control::Approve as i32, false)] {
            let state: Shared = Arc::new(Mutex::new(SessionState::default()));
            let (tx, mut rx) = mpsc::channel(8);
            let inb = Inbound {
                control,
                conversation_ref: "c".into(),
                idempotency_key: "k".into(),
                approval_id: HARNESS_APPROVAL_ID.into(),
                arguments_sha256: if ok { HARNESS_APPROVAL_SHA256.into() } else { "NOT-HEX".into() },
                ..Default::default()
            };
            let drop_conn = handle_inbound(&state, &tx, inb, true, &Features { approvals: true, ..Default::default() }).await;
            assert!(!drop_conn);
            let r = state.lock().unwrap().report.clone();
            if ok {
                assert!(r.passed.iter().any(|p| p == APPROVAL_CONTROL), "{r:#?}");
            } else {
                assert!(r.failed.iter().any(|f| f.check == APPROVAL_CONTROL), "{r:#?}");
            }
            assert!(!r.passed.iter().any(|p| p == CANCEL_CONTROL), "an approval control is not judged as a cancel");
            let start = rx.recv().await.unwrap().unwrap();
            assert!(matches!(start.payload, Some(CoordinatorPayload::OutboundStart(_))));
            match rx.recv().await.unwrap().unwrap().payload {
                Some(CoordinatorPayload::OutboundEnd(e)) => {
                    let err = e.error.expect("an error End");
                    assert_eq!(
                        (err.code.as_str(), err.message.as_str()),
                        ("no_pending_approval", "No pending approval matches that code.")
                    );
                }
                other => panic!("expected an End, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_harness_sends_tool_activity_and_drops_chunks_only_for_what_the_adapter_declared() {
        use kubeclaw_proto::channel::{ReplyMode, ToolActivityLevel, ToolActivityPhase};
        let inb = Inbound { conversation_ref: "c".into(), ..Default::default() };
        assert!(tool_activity_for(&Features::default(), "t", &inb).is_empty());
        let status = tool_activity_for(
            &Features { tool_activity: ToolActivityLevel::ToolActivityStatus as i32, ..Default::default() },
            "t",
            &inb,
        );
        assert_eq!(status.len(), 2);
        assert_eq!(status[0].phase, ToolActivityPhase::Started as i32);
        assert_eq!(status[1].phase, ToolActivityPhase::Finished as i32);
        assert!(status.iter().all(|e| e.arguments_json.is_empty() && e.result_text.is_empty() && e.call_index == 1));
        let detail = tool_activity_for(
            &Features { tool_activity: ToolActivityLevel::ToolActivityDetail as i32, ..Default::default() },
            "t",
            &inb,
        );
        assert!(!detail[0].arguments_json.is_empty() && !detail[1].result_text.is_empty());
        let streaming = |m: ReplyMode| Features { streaming: true, reply_mode: m as i32, ..Default::default() };
        assert!(reply_has_chunks(&streaming(ReplyMode::Unspecified)));
        assert!(reply_has_chunks(&streaming(ReplyMode::Narrated)));
        assert!(!reply_has_chunks(&streaming(ReplyMode::Final)));
        assert!(!reply_has_chunks(&streaming(ReplyMode::Summary)));
        assert!(!reply_has_chunks(&Features::default()));
        assert!(declares_end_only_reply(&streaming(ReplyMode::Final)) && !declares_end_only_reply(&streaming(ReplyMode::Narrated)));
        assert_eq!(TOOL_ACTIVITY_NEGOTIATION, "tool_activity_feature_honoured");
        assert_eq!(REPLY_MODE_NEGOTIATION, "reply_mode_feature_honoured");
    }

    #[test]
    fn the_harness_sends_thinking_frames_only_to_an_adapter_that_declared_them() {
        use kubeclaw_proto::channel::ThinkingLevel;
        let inb = Inbound { conversation_ref: "c".into(), ..Default::default() };
        assert!(thinking_for(&Features::default(), "t", &inb).is_empty());
        assert!(thinking_for(&Features { thinking: 99, ..Default::default() }, "t", &inb).is_empty());
        let frames = thinking_for(&Features { thinking: ThinkingLevel::ThinkingStream as i32, ..Default::default() }, "t", &inb);
        assert_eq!(frames.len(), 2);
        assert!(!frames[0].redacted && frames[0].text_delta == HARNESS_THINKING_TEXT && frames[0].model_call == 1);
        assert!(frames[1].redacted && frames[1].text_delta.is_empty());
        assert_eq!(THINKING_NEGOTIATION, "thinking_feature_honoured");
    }

    #[test]
    fn the_harness_sends_tool_failures_only_to_an_adapter_that_declared_tool_events() {
        assert!(tool_failures_for(&Features::default()).is_empty());
        let f = tool_failures_for(&Features { tool_events: true, ..Default::default() });
        assert_eq!(f.len(), 2);
        assert_eq!((f[0].tool.as_str(), f[0].code.as_str(), f[0].message.as_str()), (HARNESS_TOOL_NAME, "tool_error", "the tool reported an error"));
        assert_eq!((f[1].tool.as_str(), f[1].code.as_str()), (HARNESS_TOOL_NAME, "future_code"), "an unknown code, on purpose");
        assert!(!f[1].message.is_empty());
        assert_eq!(TOOL_EVENTS_NEGOTIATION, "tool_events_feature_honoured");
    }
}

//! Tool-approval primitives (spec 3.4-3.7, 4.2): the code generator, the `/approve` / `/deny` parser, the canonical
//! argument renderer, the `gated()` predicate and the in-memory pending registry. Pure and I/O-free; the turn loop and
//! the channel wire them in.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use tokio::time::Instant;
use uuid::Uuid;

use kubeclaw_store::agent_run::RunAttachment;
use kubeclaw_store::approval_request::ApprovalRow;
use kubeclaw_store::PrincipalId;

use crate::turn::control::SlotKey;
use crate::turn::tools::ToolSource;

/// 31 characters: digits and capitals without the confusable `0 1 I L O`.
pub const CODE_ALPHABET: &[u8; 31] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
pub const CODE_LEN: usize = 6;
/// Default for `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (docs/specs/2026-11-09-v2-approval-args-ceiling.md): the largest
/// canonical-args size (bytes) a prompt may show; over it the call is refused with `args_too_large`.
pub const DEFAULT_APPROVAL_MAX_ARGS_BYTES: usize = 4000;
/// The bounds `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` accepts; also what `TurnControl::with_approval_max_args_bytes` clamps to.
pub const MIN_APPROVAL_MAX_ARGS_BYTES: usize = 1000;
pub const MAX_APPROVAL_MAX_ARGS_BYTES: usize = 32768;
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;

/// A byte is accepted only below 248 = 31 * 8, so `% 31` is unbiased.
const REJECT_AT: u8 = 248;

pub fn generate_code() -> String {
    let mut buf = [0u8; 32];
    loop {
        OsRng.fill_bytes(&mut buf);
        if let Some(c) = code_from_bytes(&mut buf.iter().copied()) {
            return c;
        }
    }
}

/// Pure core of `generate_code`: rejection-samples `CODE_LEN` characters, `None` if the bytes run out first.
pub fn code_from_bytes(bytes: &mut impl Iterator<Item = u8>) -> Option<String> {
    let mut code = String::with_capacity(CODE_LEN);
    for b in bytes {
        if b >= REJECT_AT {
            continue;
        }
        code.push(CODE_ALPHABET[(b % 31) as usize] as char);
        if code.len() == CODE_LEN {
            return Some(code);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Deny,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// `code: None` = a token is present but is not a well-formed code (the no-match path, not usage).
    Decide {
        decision: Decision,
        code: Option<String>,
    },
    Usage,
}

/// `None` = not a command (an ordinary message).
pub fn parse_command(effective_text: &str) -> Option<Command> {
    let t = effective_text.trim_start();
    let (word, rest) = match t.find(char::is_whitespace) {
        Some(i) => t.split_at(i),
        None => (t, ""),
    };
    let decision = if word.eq_ignore_ascii_case("/approve") {
        Decision::Approve
    } else if word.eq_ignore_ascii_case("/deny") {
        Decision::Deny
    } else {
        return None;
    };
    let mut tokens = rest.split_whitespace();
    let (Some(tok), None) = (tokens.next(), tokens.next()) else {
        return Some(Command::Usage);
    };
    let upper = tok.to_ascii_uppercase();
    let well_formed = upper.len() == CODE_LEN && upper.bytes().all(|b| CODE_ALPHABET.contains(&b));
    Some(Command::Decide {
        decision,
        code: well_formed.then_some(upper),
    })
}

/// Compact JSON with object keys sorted at every level (independent of serde_json's `preserve_order`).
pub fn canonical_args(args: &Value) -> String {
    /// A JSON string literal; bidi controls and invisible format characters become lowercase `\uXXXX`, so the shown
    /// text cannot differ from what runs (the escaped text parses back to the identical value).
    fn string_lit(s: &str, out: &mut String) {
        for c in serde_json::to_string(s).unwrap_or_default().chars() {
            if matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}'
                | '\u{061c}' | '\u{2060}' | '\u{feff}')
            {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
        }
    }
    fn write(v: &Value, out: &mut String) {
        match v {
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(x, out);
                }
                out.push(']');
            }
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    string_lit(k, out);
                    out.push(':');
                    write(&m[k], out);
                }
                out.push('}');
            }
            Value::String(st) => string_lit(st, out),
            scalar => out.push_str(&serde_json::to_string(scalar).unwrap_or_default()),
        }
    }
    let mut out = String::new();
    write(args, &mut out);
    out
}

/// The parked-approval notice settings (`KUBECLAW_PARKED_APPROVAL_NOTICES`, `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS`,
/// `KUBECLAW_APPROVAL_UI_URL`, docs/specs/2026-11-25-v2-parked-approval-notices.md A6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedNoticeSettings {
    pub enabled: bool,
    pub arguments: bool,
    pub ui_url: Option<String>,
}

impl Default for ParkedNoticeSettings {
    fn default() -> Self {
        Self { enabled: true, arguments: false, ui_url: None }
    }
}

/// Everything a parked-approval notice shows (A3). `code` is the plaintext code: it is only ever formatted into the returned text.
pub struct ParkedNoticeInput<'a> {
    pub approval_id: Uuid,
    pub tool: &'a str,
    pub profile: &'a str,
    pub canonical_args: &'a str,
    pub arguments_sha256: &'a str,
    pub code: &'a str,
    pub expires_at: DateTime<Utc>,
    pub max_args_bytes: usize,
    /// The capability that started the run (a validated name), or `None` for a model-started run.
    pub started_by_capability: Option<&'a str>,
}

/// A name for interpolation between backticks: backticks and control (Cc) and format (Cf) characters are dropped, so a name can neither close
/// the code span nor carry a bidi override or a line break. Tool and profile names are validated upstream; this is the defensive layer.
fn inline_code(name: &str) -> String {
    name.chars().filter(|c| *c != '`' && !c.is_control() && !crate::turn::rich::is_format_char(*c)).collect()
}

/// A3: renders a parked request's `created` notice and says whether `/approve` may decide it from the channel. Default mode: the tool, the
/// profile, the first 12 hex characters of the arguments digest, the UI link when configured, `/deny CODE` and the expiry. With
/// `settings.arguments`, and ONLY when the full canonical arguments fit `max_args_bytes`, the notice also shows them (already escaped by
/// [`canonical_args`], as in a turn's prompt) and offers `/approve CODE`; otherwise it falls back to the default text and the second value
/// is `false`. The approve flag is true exactly when the arguments are in the text.
pub fn render_parked_notice(settings: &ParkedNoticeSettings, n: &ParkedNoticeInput<'_>) -> (String, bool) {
    let fingerprint: String = n.arguments_sha256.chars().take(12).collect();
    let link = settings.ui_url.as_deref().map(|u| format!("{u}#approval={}", n.approval_id));
    let expiry = format!("Expires at {} UTC.", n.expires_at.format("%Y-%m-%d %H:%M"));
    let head = format!(
        "kubeclaw: A background task (profile `{}`) is waiting for your approval to call `{}`",
        inline_code(n.profile),
        inline_code(n.tool)
    );
    let by = n.started_by_capability.map(|c| format!(" It was started by capability `{}`.", inline_code(c))).unwrap_or_default();
    if settings.arguments && n.canonical_args.len() <= n.max_args_bytes {
        let review = link.map(|l| format!(" You can also review it in the approval UI: {l}.")).unwrap_or_default();
        let text = format!(
            "{head} with these arguments:\n{}\n(arguments fingerprint `{fingerprint}`).{by}{review} To allow it, reply: /approve {}. To refuse it, reply: /deny {}. {expiry}",
            n.canonical_args, n.code, n.code
        );
        return (text, true);
    }
    let ui = link.map(|l| format!(": {l}")).unwrap_or_default();
    let text = format!(
        "{head} (arguments fingerprint `{fingerprint}`).{by} Review and approve it in the approval UI{ui}. To refuse it here, reply: /deny {}. {expiry}",
        n.code
    );
    (text, false)
}

pub fn render_prompt(tool: &str, canonical_args: &str, code: &str, expires_at: DateTime<Utc>, seconds: u64) -> String {
    render_prompt_noted(tool, canonical_args, code, expires_at, seconds, None)
}

/// [`render_prompt`] plus, when a guard rewrote the arguments shown, the line `arguments were modified by guard <cap>` directly
/// under them (docs/specs/2026-10-30-v2-tool-call-guard.md 4.6). `rewritten_by` is a validated capability name.
pub fn render_prompt_noted(
    tool: &str,
    canonical_args: &str,
    code: &str,
    expires_at: DateTime<Utc>,
    seconds: u64,
    rewritten_by: Option<&str>,
) -> String {
    render_prompt_asked(tool, canonical_args, code, expires_at, seconds, rewritten_by, None, &[])
}

/// [`render_prompt_noted`] plus, per guard that asked for the approval (capability-name order), the line
/// `approval requested by guard <cap>` and, when it gave one, `reason given by guard <cap>: "<reason>"`
/// (docs/specs/2026-11-12-v2-tool-call-ask.md 4.4). Capability names are validated; each reason is already sanitised to one line.
///
/// `rationale` is the model's stated reason (docs/specs/2026-11-21-v2-tool-call-rationale.md D12): when present, one quoted
/// line right after the arguments. It is UNTRUSTED but already sanitised (one line, no control or format characters), so it
/// cannot start a line of its own, let alone an `/approve` or `/deny` one.
#[allow(clippy::too_many_arguments)]
pub fn render_prompt_asked(
    tool: &str,
    canonical_args: &str,
    code: &str,
    expires_at: DateTime<Utc>,
    seconds: u64,
    rewritten_by: Option<&str>,
    rationale: Option<&str>,
    asked_by: &[(&str, Option<&str>)],
) -> String {
    render_prompt_in_run(tool, canonical_args, code, expires_at, seconds, rewritten_by, rationale, asked_by, None, None)
}

/// [`render_prompt_asked`] plus, for a request raised inside a subagent run, the line `This request comes from a subagent run
/// (<profile>).` after the arguments. The profile name is a validated identifier, never model text.
#[allow(clippy::too_many_arguments)]
pub fn render_prompt_in_run(
    tool: &str,
    canonical_args: &str,
    code: &str,
    expires_at: DateTime<Utc>,
    seconds: u64,
    rewritten_by: Option<&str>,
    rationale: Option<&str>,
    asked_by: &[(&str, Option<&str>)],
    run_profile: Option<&str>,
    // A nested gateway call's caller (`claims.via`, token-derived): the assistant is not the one asking.
    origin: Option<&str>,
) -> String {
    let mut note = run_profile.map(|p| format!("\nThis request comes from a subagent run ({p}).")).unwrap_or_default();
    // A link_device card shows only the two sanitised, capped values the tool reads, then its note.
    let link_card = (tool == crate::identity_link::LINK_DEVICE_TOOL).then(|| crate::identity_link::approval_card(canonical_args));
    let canonical_args = link_card.as_ref().map_or(canonical_args, |(args, _)| args.as_str());
    if let Some((_, line)) = &link_card {
        note.push_str(&format!("\n{line}"));
    }
    if let Some(o) = origin {
        note.push_str(&format!("\nThis call is made by {o}, not by the assistant directly."));
    }
    note.push_str(&rationale
        // JSON string encoding: an embedded `"` or `\\` is escaped, so the quote cannot appear to close early.
        .map(|r| format!("\nThe assistant gave this reason (unverified): {}", serde_json::Value::from(r).to_string()))
        .unwrap_or_default());
    if let Some(c) = rewritten_by {
        note.push_str(&format!("\n{}", super::hooks::arguments_modified_note(c)));
    }
    for (cap, reason) in asked_by {
        note.push_str(&format!("\napproval requested by guard {cap}"));
        if let Some(r) = reason {
            note.push_str(&format!("\nreason given by guard {cap}: \"{r}\""));
        }
    }
    format!(
        "Approval needed: the assistant wants to run the tool {tool} with these arguments:\n{canonical_args}{note}\n\n\
         To allow it, reply: /approve {code}\nTo refuse it, reply: /deny {code}\n\
         This request expires at {} UTC (in {seconds} seconds).",
        expires_at.format("%H:%M:%S")
    )
}

/// Whether a call to a tool of this source needs approval (spec 4.1). Hooks and every builtin but `kubeclaw/link_device` are never gated.
pub fn gated(source: &ToolSource) -> bool {
    match source {
        ToolSource::Registry(m) => m.requires_approval,
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => capability.approval_gated(raw_tool_name),
        // `kubeclaw/link_device` is always gated, whatever `approval_tools` says: the model chooses which device identity is linked to
        // the user's account. Every other builtin is never gated.
        ToolSource::Builtin(b) => b.name() == crate::identity_link::LINK_DEVICE_TOOL,
        // The outer call is never gated (profile authorization is its gate); a run's inner calls exclude every gated tool (Q6/Q7).
        ToolSource::Agent { .. } => false,
        // Tool level, no arguments: conservative (docs/specs/2026-11-26-v2-sandbox-exec.md S16). `effective_tools` drops the tool when no
        // approval is reachable; whether a CALL is gated is `gated_with` on the call's own entry.
        ToolSource::Sandbox(_) => true,
    }
}

/// Whether a call of this source is decided per call (its key carries the digest of its arguments) even though it is statically gated: a
/// sandbox call and a `kubeclaw/link_device` call. `ApprovalKey::stored` reads the `sandbox_approval` and `link_device` reasons the same way.
pub fn decided_per_call(source: &ToolSource) -> bool {
    matches!(source, ToolSource::Sandbox(_)) || matches!(source, ToolSource::Builtin(b) if b.name() == crate::identity_link::LINK_DEVICE_TOOL)
}

/// `gated`, ORed with the operator egress profile's `requires_approval` (P9). The flag applies to registry tools only.
///
/// A sandbox call is decided per call (S16): `source` is then the snapshot NARROWED to the called sandbox (`SandboxSnapshot::only`), and the
/// call is gated when that entry says `approval: always` or its bound egress profile requires approval.
pub fn gated_with(source: &ToolSource, profile_requires_approval: bool) -> bool {
    match source {
        ToolSource::Sandbox(snapshot) => profile_requires_approval || snapshot.entries.values().any(|e| e.gated()),
        _ => gated(source) || (profile_requires_approval && matches!(source, ToolSource::Registry(_))),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NoMatch;

/// Lowercase hex SHA-256 of the canonical argument string (spec 3, digest rule): what a decision binds to.
pub fn arguments_sha256(canonical: &str) -> String {
    Sha256::digest(canonical.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A5: the at-rest form of a parked request's channel code (lowercase hex SHA-256 of the uppercase code).
pub fn code_hash(code: &str) -> String {
    arguments_sha256(code)
}

/// A12: the failed-code limiter of the parked fallback, as rows shared by every replica (HA-D19; arithmetic and SQL in
/// `kubeclaw_store::code_attempt`). Per (instance, conversation_ref, principal): after `MAX_FAILURES` failed parked lookups within a sliding
/// `WINDOW`, further codes of that key are answered with the failure text, without a lookup, for `WINDOW`. Registry-path failures are never
/// recorded. Keyed by principal so another member of a shared conversation cannot lock the owner out. A database error FAILS CLOSED
/// (`blocked` answers true).
pub struct CodeLimiter {
    pool: sqlx::PgPool,
}

impl CodeLimiter {
    pub const MAX_FAILURES: usize = kubeclaw_store::code_attempt::MAX_FAILURES;
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(kubeclaw_store::code_attempt::WINDOW_SECS as u64);

    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }

    /// Whether lookups of this key are currently refused (`now: None` is the database's clock).
    pub async fn blocked(&self, instance: &str, conversation_ref: &str, principal: Uuid, now: Option<chrono::DateTime<chrono::Utc>>) -> bool {
        let key = kubeclaw_store::code_attempt::code_key(instance, conversation_ref, principal);
        match kubeclaw_store::code_attempt::blocked_at(&self.pool, now, &key).await {
            Ok(b) => b,
            Err(error) => {
                tracing::warn!(?error, "reading the approval-code limiter failed; refusing the lookup");
                true
            }
        }
    }

    /// Records one failed parked lookup; the tenth within the window starts the block.
    pub async fn record_failure(&self, instance: &str, conversation_ref: &str, principal: Uuid, now: Option<chrono::DateTime<chrono::Utc>>) {
        let key = kubeclaw_store::code_attempt::code_key(instance, conversation_ref, principal);
        if let Err(error) = kubeclaw_store::code_attempt::record_failure_at(&self.pool, now, &key).await {
            tracing::warn!(?error, "recording a failed approval code failed");
        }
    }
}

macro_rules! wire_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        pub enum $name {
            $(#[serde(rename = $s)] $variant),+
        }

        impl $name {
            /// Every variant, generated from the same list as the enum (it cannot drift).
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some($name::$variant),)+ _ => None }
            }
        }
    };
}

wire_enum! {
    /// The state machine of an approval (spec 3, D2).
    ApprovalState {
        Pending => "pending",
        Approved => "approved",
        Denied => "denied",
        Expired => "expired",
        Cancelled => "cancelled",
        Refused => "refused",
    }
}

wire_enum! {
    /// How an approval left `pending` (spec 3, D2).
    Resolution {
        Channel => "channel",
        Api => "api",
        Admin => "admin",
        Delegate => "delegate",
        Timeout => "timeout",
        TurnCancelled => "turn_cancelled",
        RecordFailed => "record_failed",
        CoordinatorRestart => "coordinator_restart",
        RepeatDeclined => "repeat_declined",
        ApprovalBacklog => "approval_backlog",
    }
}

/// The approval object of spec 4.1 without its arguments. `principal` is the owner and is never serialized.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub id: Uuid,
    #[serde(skip)]
    pub principal: PrincipalId,
    /// The lifecycle value. Serialized as `status` (programme spec convention 8); the channel protocol's `Approval.state` is built by
    /// [`ApprovalView::to_proto`] and keeps its name.
    #[serde(rename = "status")]
    pub state: ApprovalState,
    pub resolution: Option<Resolution>,
    pub tool: String,
    pub source: Value,
    pub reasons: Value,
    pub rewritten_by: Option<String>,
    pub arguments_sha256: String,
    pub turn_id: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    #[serde(serialize_with = "crate::admin::timefmt::ser::dt")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "crate::admin::timefmt::ser::dt")]
    pub expires_at: DateTime<Utc>,
    #[serde(serialize_with = "crate::admin::timefmt::ser::opt")]
    pub decided_at: Option<DateTime<Utc>>,
    /// The model's sanitized stated reason for the call: UNTRUSTED text for display and audit only (string or null).
    pub rationale: Option<String>,
    /// P12: the subagent run the request was raised inside (`null` for a turn's own call).
    pub agent_run: Option<AgentRunLabel>,
    /// P12: whether the request is a parked background run's (durable, not registry-backed). Always `false` for a foreground request.
    pub parked: bool,
    /// A7 (docs/specs/2026-11-25-v2-parked-approval-notices.md): whether the request's channel notice was delivered. Always `false` for a
    /// foreground request. The code is never part of a view.
    pub announced: bool,
    /// D10 (docs/specs/2026-12-05-v2-delegated-access.md): the delegate that decided the request (resolution `delegate`), `null`
    /// otherwise.
    pub decided_by: Option<DeciderLabel>,
    /// `capability:<name>` when a capability started the background run the request was raised in; `null` otherwise. Never reaches the
    /// channel protocol ([`ApprovalView::to_proto`]).
    pub started_via: Option<String>,
    /// The parent task of that run's task (the capability's own task): `{id, external_id}`, or `null`.
    pub parent_task: Option<ParentTaskLabel>,
}

/// The task a capability-started run belongs under, as an approval names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParentTaskLabel {
    pub id: Uuid,
    pub external_id: String,
}

/// The delegate behind a `delegate` resolution as it is named in a view: the user reference `{id, username, integration}`, with the
/// delegate's real flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeciderLabel {
    pub id: Uuid,
    pub username: String,
    pub integration: bool,
}

impl Serialize for DeciderLabel {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut o = s.serialize_struct("DeciderLabel", 3)?;
        o.serialize_field("id", &self.id)?;
        o.serialize_field("username", &self.username)?;
        o.serialize_field("integration", &self.integration)?;
        o.end()
    }
}

/// P12: where an in-run approval request comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentRunLabel {
    pub id: Uuid,
    pub profile: String,
    /// `foreground` or `background`.
    pub mode: String,
    /// The API key that started the run (an API run or a direct tool call started with a key); `null` otherwise.
    pub api_key: Option<ApiKeyLabel>,
}

/// An API key as it is named to its own user and to operators: the id and the name, never the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiKeyLabel {
    pub id: Uuid,
    pub name: String,
}

impl From<&ApprovalRow> for ApprovalView {
    fn from(r: &ApprovalRow) -> Self {
        ApprovalView {
            id: r.id,
            principal: PrincipalId(r.principal),
            // The table's CHECK constraints keep both columns inside the enums; a stray value reads as a cancelled approval.
            state: ApprovalState::parse(&r.state).unwrap_or(ApprovalState::Cancelled),
            resolution: r.resolution.as_deref().and_then(Resolution::parse),
            tool: r.tool.clone(),
            source: r.source.clone(),
            reasons: r.reasons.clone(),
            rewritten_by: r.rewritten_by.clone(),
            arguments_sha256: r.arguments_sha256.clone(),
            turn_id: r.turn_id.clone(),
            channel_instance: r.channel_instance.clone(),
            conversation_ref: r.conversation_ref.clone(),
            created_at: r.created_at,
            expires_at: r.expires_at,
            decided_at: r.decided_at,
            rationale: r.rationale.clone(),
            // P12: the label comes from the row's LEFT JOIN of its run (`None` for a turn's own call or an erased run).
            agent_run: match (r.agent_run_id, &r.agent_profile, &r.agent_mode) {
                (Some(id), Some(profile), Some(mode)) => Some(AgentRunLabel {
                    id,
                    profile: profile.clone(),
                    mode: mode.clone(),
                    api_key: r.agent_api_key_id.zip(r.agent_api_key_name.clone()).map(|(id, name)| ApiKeyLabel { id, name }),
                }),
                _ => None,
            },
            parked: r.parked,
            announced: r.announced,
            decided_by: r.decided_by_delegate.zip(r.decided_by_username.clone()).map(|(id, username)| DeciderLabel { id, username, integration: r.decided_by_integration.unwrap_or(false) }),
            started_via: r.started_via.clone(),
            parent_task: r.parent_task_id.zip(r.parent_task_external_id.clone()).map(|(id, external_id)| ParentTaskLabel { id, external_id }),
        }
    }
}

impl ApprovalView {
    /// The channel wire form: nullable fields are empty strings, timestamps RFC 3339 UTC.
    pub fn to_proto(&self) -> kubeclaw_proto::channel::Approval {
        let ts = |t: &DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Millis, true);
        kubeclaw_proto::channel::Approval {
            id: self.id.to_string(),
            state: self.state.as_str().to_string(),
            resolution: self.resolution.map(|r| r.as_str().to_string()).unwrap_or_default(),
            tool: self.tool.clone(),
            source_json: self.source.to_string(),
            reasons_json: self.reasons.to_string(),
            rewritten_by: self.rewritten_by.clone().unwrap_or_default(),
            arguments_sha256: self.arguments_sha256.clone(),
            turn_id: self.turn_id.clone(),
            channel_instance: self.channel_instance.clone(),
            conversation_ref: self.conversation_ref.clone(),
            created_at: ts(&self.created_at),
            expires_at: ts(&self.expires_at),
            decided_at: self.decided_at.as_ref().map(ts).unwrap_or_default(),
            rationale: self.rationale.clone().unwrap_or_default(),
        }
    }
}

/// The `source` object of spec 4.1.
///
/// For an Agent call with passed attachments (spec A11, amending D9) the object also carries `attachments`: `[{name, mime,
/// size}]`, `name` being the stored name (or `null` when it has none). The key is OMITTED when none were passed. The handle
/// and the sha are never emitted. Names are re-clipped to 200 characters with control characters removed here (they are
/// already sanitised at admission; this keeps the approval source safe on its own).
pub fn approval_source(source: &ToolSource, agent_profile: Option<&str>, attachments: Option<&[RunAttachment]>) -> Value {
    match source {
        ToolSource::Capability { capability, .. } => {
            serde_json::json!({"kind": "capability", "capability": capability.name})
        }
        ToolSource::Registry(_) => serde_json::json!({"kind": "registry"}),
        // The wire `kind` is an open string: `capability`, `registry` (a registry tool or a built-in) and `agent` (the outer
        // `kubeclaw/run_agent` / `start_agent` call, reached when a guard `ask`s on it). `profile` is the admitted profile's
        // name (from the AgentAdmission, never the raw arguments); absent when the call reached the gate without one.
        // Spelled out per variant: a new source must choose here.
        ToolSource::Builtin(_) => serde_json::json!({"kind": "registry"}),
        // `kubeclaw/sandbox_exec` (S16): the source kind is `sandbox`; the approval UI renders it as text.
        ToolSource::Sandbox(_) => serde_json::json!({"kind": "sandbox"}),
        ToolSource::Agent { .. } => {
            let mut v = serde_json::json!({"kind": "agent"});
            if let Some(profile) = agent_profile {
                v["profile"] = serde_json::json!(profile);
            }
            insert_attachments(&mut v, attachments);
            v
        }
    }
}

/// The approval `source` of a nested gateway call (C7): the callee `capability` the gated tool belongs to and the `caller` (the delegation's
/// `via`, `capability:<name>`) that made the call. Decisions are never shared between callers.
pub fn gateway_approval_source(capability: &str, caller: &str) -> Value {
    serde_json::json!({"kind": "gateway", "capability": capability, "caller": caller})
}

fn insert_attachments(v: &mut Value, attachments: Option<&[RunAttachment]>) {
    let Some(list) = attachments.filter(|l| !l.is_empty()) else { return };
    let items: Vec<Value> = list
        .iter()
        .map(|a| {
            let name = a.name.as_deref().map(|n| n.chars().filter(|c| !c.is_control()).take(200).collect::<String>());
            serde_json::json!({"name": name, "mime": a.mime, "size": a.size})
        })
        .collect();
    v["attachments"] = Value::Array(items);
}

/// The `reasons` array of spec 4.1: why the call needed approval, then one `guard_ask` per asking guard.
pub fn approval_reasons(
    source: &ToolSource,
    profile_requires_approval: bool,
    asked_by: &[(&str, Option<&str>)],
    arguments: &Value,
) -> Value {
    let mut out = Vec::new();
    match source {
        ToolSource::Registry(m) => {
            if m.requires_approval {
                out.push(serde_json::json!({"kind": "requires_approval"}));
            }
            if profile_requires_approval {
                out.push(serde_json::json!({"kind": "egress_profile"}));
            }
        }
        ToolSource::Capability { .. } => {
            if gated(source) {
                out.push(serde_json::json!({"kind": "approval_tools"}));
            }
        }
        // S16: `sandbox_approval` whenever the call is statically gated (its sandbox says `always`, or a bound profile requires approval),
        // which `ApprovalKey::stored` reads as "decided per call"; `egress_profile` beside it when the profile is the reason or one of them.
        ToolSource::Sandbox(_) => {
            if gated_with(source, profile_requires_approval) {
                out.push(serde_json::json!({"kind": "sandbox_approval"}));
            }
            if profile_requires_approval {
                out.push(serde_json::json!({"kind": "egress_profile"}));
            }
        }
        // `kubeclaw/link_device`: the reason carries the hash of the identity asked for, so `ApprovalKey::stored` decides it per call.
        ToolSource::Builtin(_) => {
            if gated(source) {
                let hash = crate::identity_link::identity_hash_of(arguments);
                out.push(serde_json::json!({"kind": "link_device", "identity": hash}));
            }
        }
        ToolSource::Agent { .. } => {}
    }
    for (cap, message) in asked_by {
        let mut r = serde_json::json!({"kind": "guard_ask", "guard": cap});
        if let Some(m) = message {
            r["message"] = Value::String((*m).to_string());
        }
        out.push(r);
    }
    Value::Array(out)
}

/// Where a decision came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Surface {
    Channel,
    Api,
    Admin(PrincipalId),
    /// A delegate of the owner (D10): who decided and the grant that allowed it.
    Delegate(DelegateRef),
}

/// The delegate of a [`Surface::Delegate`] decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateRef {
    pub id: PrincipalId,
    pub username: String,
    pub integration: bool,
    pub grant_id: Uuid,
}

impl DelegateRef {
    /// The label a resolved view carries.
    pub fn label(&self) -> DeciderLabel {
        DeciderLabel { id: self.id.0, username: self.username.clone(), integration: self.integration }
    }

    /// What the stored row records.
    pub fn decision(&self) -> kubeclaw_store::approval_request::DelegateDecision {
        kubeclaw_store::approval_request::DelegateDecision { delegate: self.id.0, grant_id: self.grant_id }
    }
}

impl Surface {
    /// The audit `via` (spec 3, D15).
    pub fn via(&self, channel_instance: &str) -> String {
        match self {
            Surface::Channel => format!("channel:{channel_instance}"),
            Surface::Api => "api".to_string(),
            Surface::Admin(p) => format!("admin:{}", p.0),
            Surface::Delegate(d) => format!("delegate:{}", d.id.0),
        }
    }

    /// The delegate behind this surface, if it is one.
    pub fn delegate(&self) -> Option<&DelegateRef> {
        match self {
            Surface::Delegate(d) => Some(d),
            _ => None,
        }
    }

    pub fn resolution(&self) -> Resolution {
        match self {
            Surface::Channel => Resolution::Channel,
            Surface::Api => Resolution::Api,
            Surface::Admin(_) => Resolution::Admin,
            Surface::Delegate(_) => Resolution::Delegate,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ApprovalEvent {
    Created(ApprovalView),
    Resolved(ApprovalView),
}

const EVENT_CAPACITY: usize = 256;

struct Entry {
    id: Uuid,
    code: String,
    deadline: Instant,
    view: ApprovalView,
    canonical_args: String,
    /// O3: the `invoke` resources the call needs; `None` records nothing (not decidable by a delegate). Never serialized.
    required: Option<Vec<String>>,
    published: bool,
}

impl Entry {
    fn visible(&self) -> bool {
        self.published && Instant::now() < self.deadline
    }
}

#[derive(Default)]
struct Inner {
    slots: HashMap<SlotKey, Entry>,
    /// id -> the slot holding that entry.
    by_id: HashMap<Uuid, SlotKey>,
}

impl Inner {
    fn remove_slot(&mut self, key: &SlotKey) -> Option<Entry> {
        let e = self.slots.remove(key)?;
        self.by_id.remove(&e.id);
        Some(e)
    }

    fn entry(&self, id: Uuid) -> Option<&Entry> {
        self.slots.get(self.by_id.get(&id)?)
    }

    fn remove_id(&mut self, id: Uuid) -> Option<Entry> {
        let key = self.by_id.get(&id)?.clone();
        self.remove_slot(&key)
    }
}

/// At most one pending approval per conversation slot (turns per slot are sequential), indexed by id as well. A statically
/// approval-gated call is a barrier in the parallel schedule: it never overlaps any other call of its turn. A call a guard asked
/// about is not: it can prompt while earlier admitted siblings of its segment are still running
/// (docs/specs/2026-11-12-v2-tool-call-ask.md section 3). Whoever removes an entry decides it.
pub struct ApprovalRegistry {
    inner: Mutex<Inner>,
    events: broadcast::Sender<ApprovalEvent>,
    /// The activity hub that sees every event before subscribers do (docs/specs/2026-11-27-v2-activity.md E2).
    activity: Option<std::sync::Arc<crate::activity::ActivityHub>>,
}

impl Default for ApprovalRegistry {
    fn default() -> Self {
        ApprovalRegistry { inner: Mutex::default(), events: broadcast::channel(EVENT_CAPACITY).0, activity: None }
    }
}

/// Removes its entry on drop, but only while the entry is still the one it registered (same id and code).
pub struct Guard<'a> {
    registry: &'a ApprovalRegistry,
    id: Uuid,
    code: String,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut inner = self.registry.lock();
        if inner.entry(self.id).is_some_and(|e| e.code == self.code) {
            inner.remove_id(self.id);
        }
    }
}

/// Returned by `register` when the slot already has a pending entry (a bug in the caller; it fails the call closed).
#[derive(Debug, PartialEq, Eq)]
pub struct Collision;

/// What `register` hands the gate. `expires_at` is for display only; expiry is tracked on the tokio clock, and `deadline` is
/// the instant the registry itself expires the entry at (the gate waits until exactly it).
pub struct Registered<'a> {
    pub code: String,
    pub guard: Guard<'a>,
    pub expires_at: DateTime<Utc>,
    pub deadline: Instant,
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds every emitted event to `hub` as well.
    pub fn with_activity(mut self, hub: std::sync::Arc<crate::activity::ActivityHub>) -> Self {
        self.activity = Some(hub);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers the single pending entry of `key`, unpublished. It sets `view.expires_at`.
    pub fn register(
        &self,
        key: &SlotKey,
        view: ApprovalView,
        canonical_args: String,
        timeout: Duration,
    ) -> Result<Registered<'_>, Collision> {
        self.register_with(key, view, canonical_args, None, timeout)
    }

    /// [`Self::register`] with the call's required resources (O3).
    pub fn register_with(
        &self,
        key: &SlotKey,
        mut view: ApprovalView,
        canonical_args: String,
        required: Option<Vec<String>>,
        timeout: Duration,
    ) -> Result<Registered<'_>, Collision> {
        let mut inner = self.lock();
        // An entry past its deadline is vacant: replace it.
        if inner.slots.get(key).is_some_and(|e| Instant::now() < e.deadline) {
            return Err(Collision);
        }
        inner.remove_slot(key);
        let code = generate_code();
        let expires_at = Utc::now() + chrono::Duration::from_std(timeout).unwrap_or_else(|_| chrono::Duration::zero());
        view.expires_at = expires_at;
        let id = view.id;
        let deadline = Instant::now() + timeout;
        inner.by_id.insert(id, key.clone());
        inner.slots.insert(
            key.clone(),
            Entry {
                id,
                code: code.clone(),
                deadline,
                view,
                canonical_args,
                required,
                published: false,
            },
        );
        Ok(Registered {
            code: code.clone(),
            guard: Guard { registry: self, id, code },
            expires_at,
            deadline,
        })
    }

    /// Makes the entry visible to the API, admin and list surfaces.
    pub fn publish(&self, id: Uuid) {
        let mut inner = self.lock();
        if let Some(key) = inner.by_id.get(&id).cloned() {
            if let Some(e) = inner.slots.get_mut(&key) {
                e.published = true;
            }
        }
    }

    /// Removes the entry: true when THIS call removed it. Whoever removes an entry announces its resolution, so it is announced once:
    /// the gate that read the decision, or a decider of this process that committed it first.
    pub fn take(&self, id: Uuid) -> bool {
        self.lock().remove_id(id).is_some()
    }

    /// Whether an entry for `id` is registered at all: published or not, expired or not, until the gate or a decider
    /// removes it. A stored `pending` row without one is stale.
    pub fn registered(&self, id: Uuid) -> bool {
        self.lock().entry(id).is_some()
    }

    /// A published, unexpired entry's view and canonical arguments.
    pub fn get(&self, id: Uuid) -> Option<(ApprovalView, String)> {
        let inner = self.lock();
        inner.entry(id).filter(|e| e.visible()).map(|e| (e.view.clone(), e.canonical_args.clone()))
    }

    /// A published, unexpired entry's recorded required resources (O3); `None` for no such entry and for one that records none.
    pub fn required_of(&self, id: Uuid) -> Option<Vec<String>> {
        let inner = self.lock();
        inner.entry(id).filter(|e| e.visible()).and_then(|e| e.required.clone())
    }

    /// `principal`'s published, unexpired entries, newest first.
    pub fn pending_for(&self, principal: PrincipalId) -> Vec<ApprovalView> {
        self.visible_views(|e| e.view.principal == principal)
    }

    /// Every published, unexpired entry, newest first.
    pub fn pending_all(&self) -> Vec<ApprovalView> {
        self.visible_views(|_| true)
    }

    fn visible_views(&self, keep: impl Fn(&Entry) -> bool) -> Vec<ApprovalView> {
        let inner = self.lock();
        let mut v: Vec<ApprovalView> =
            inner.slots.values().filter(|e| e.visible() && keep(e)).map(|e| e.view.clone()).collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        v
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ApprovalEvent> {
        self.events.subscribe()
    }

    /// No subscribers is not an error.
    pub fn emit(&self, ev: ApprovalEvent) {
        if let Some(hub) = &self.activity {
            hub.approval_event(&ev);
        }
        let _ = self.events.send(ev);
    }

    pub fn pending(&self, key: &SlotKey) -> bool {
        self.lock().slots.contains_key(key)
    }

    /// Whether the entry of `key` is registered but not yet published, which is until the owner's row exists (a decision before that
    /// finds no row). A prompt reaches the user first, so a test that answers the prompt at once waits on this.
    #[doc(hidden)]
    pub fn unpublished(&self, key: &SlotKey) -> bool {
        self.lock().slots.get(key).is_some_and(|e| !e.published)
    }

    /// [`Self::unpublished`] for an approval id.
    #[doc(hidden)]
    pub fn unpublished_id(&self, id: Uuid) -> bool {
        self.lock().entry(id).is_some_and(|e| !e.published)
    }
}

/// Why a gated call was refused before dispatch (spec 4.1). `reason()` is the audit reason; `text()` is what the model sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Declined,
    Expired,
    NoUser,
    ArgsTooLarge,
    PromptFailed,
    OperatorDenied,
    /// D10: the owner's designated approver (a delegate) declined. The model is not told who.
    DelegateDenied,
    /// P6: a background run that cannot park (not persisting or not resumable, or the anonymous principal).
    CannotWait,
    /// P11: a run that already asked `MAX_RUN_APPROVALS` times.
    TooManyApprovals,
    /// P16: a resumed run's `parked_call` and its request row disagree (run, digest, principal or tool): fail closed.
    Inconsistent,
    /// A capability run's call repeats one the user already declined for the same parent task: answered without a new prompt.
    RepeatDeclined,
    /// A capability run's park was refused by the per-task, per-user or hourly limit: no prompt was raised.
    ApprovalBacklog,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::Declined => "declined",
            Refusal::Expired => "expired",
            Refusal::NoUser => "no_user",
            Refusal::ArgsTooLarge => "args_too_large",
            Refusal::PromptFailed => "prompt_failed",
            Refusal::OperatorDenied => "operator_denied",
            Refusal::DelegateDenied => "delegate_denied",
            Refusal::CannotWait => "cannot_wait",
            Refusal::TooManyApprovals => "too_many_approvals",
            Refusal::Inconsistent => "inconsistent_record",
            Refusal::RepeatDeclined => "repeat_declined",
            Refusal::ApprovalBacklog => "approval_backlog",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Refusal::Declined => "The user declined this tool call.",
            Refusal::Expired => "This tool call was not approved before the approval request expired.",
            Refusal::NoUser => "This tool requires approval but no user is present to approve it.",
            Refusal::ArgsTooLarge => "This tool call needs approval but its arguments are too large to review.",
            Refusal::PromptFailed => "The approval request could not be delivered to the user, so the tool call was not run.",
            Refusal::OperatorDenied => "An operator declined this tool call.",
            Refusal::DelegateDenied => "The user's designated approver declined this tool call.",
            Refusal::CannotWait => "This tool needs approval, but this run cannot wait for one.",
            Refusal::TooManyApprovals => "This run has asked for approval too many times.",
            Refusal::Inconsistent => "The approval record for this tool call could not be verified, so the tool call was not run.",
            Refusal::RepeatDeclined => "The user declined this tool call.",
            Refusal::ApprovalBacklog => "Approval requests are limited right now. Try again later or finish without this call.",
        }
    }
}

impl Refusal {
    /// The refusal a decided parked request stands for (P10, P16): `denied` by an operator, `denied` by the owner, `refused` (a limit or a repeat), or `expired`; any
    /// other state (a cancelled request) reads as expired, the one "it was never approved" text.
    pub fn of_decided(state: &str, resolution: Option<&str>) -> Refusal {
        match (state, resolution) {
            ("denied", Some("admin")) => Refusal::OperatorDenied,
            ("denied", Some("delegate")) => Refusal::DelegateDenied,
            ("denied", _) => Refusal::Declined,
            ("refused", Some("repeat_declined")) => Refusal::RepeatDeclined,
            ("refused", _) => Refusal::ApprovalBacklog,
            _ => Refusal::Expired,
        }
    }
}

pub const RECORD_FAILED_TEXT: &str = "The approval could not be recorded, so the tool call was not run.";

/// What a refusal is remembered under: a statically gated tool by qualified name (any arguments), a guard-asked call by tool and
/// the digest of its canonical arguments (the same tool with other arguments is asked again). The digest form (P10) is what a stored
/// request carries (arguments are never stored on a request row), so a live entry and one rebuilt from the row are equal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ApprovalKey {
    Tool(String),
    Call { tool: String, arguments_sha256: String },
}

impl ApprovalKey {
    /// The key of a live call: by tool when statically gated, else by tool and the digest of `canonical_args`.
    pub fn live(statically_gated: bool, tool: &str, canonical_args: &str) -> Self {
        if statically_gated {
            ApprovalKey::Tool(tool.to_string())
        } else {
            ApprovalKey::Call { tool: tool.to_string(), arguments_sha256: arguments_sha256(canonical_args) }
        }
    }

    /// The key of a live call of `source`: a `kubeclaw/link_device` call is keyed by the identity hash its reason carries (so extra fields in
    /// the arguments never make a declined identity a new call), a sandbox call per call, else [`ApprovalKey::live`].
    pub fn of_call(source: &ToolSource, statically_gated: bool, tool: &str, canonical_args: &str, arguments: &Value) -> Self {
        if matches!(source, ToolSource::Builtin(_)) && gated(source) {
            return ApprovalKey::Call { tool: tool.to_string(), arguments_sha256: crate::identity_link::identity_hash_of(arguments) };
        }
        ApprovalKey::live(statically_gated && !decided_per_call(source), tool, canonical_args)
    }

    /// The key of a stored request (P10): by tool when its reasons name a static gate (any reason that is not a `guard_ask`), else by
    /// tool and the stored digest. Equal to [`ApprovalKey::live`] for the call that raised the request.
    pub fn stored(tool: &str, arguments_sha256: &str, reasons: &Value) -> Self {
        // A link_device request is keyed by the identity hash of its reason, as `of_call` does for the live call.
        let link = reasons.as_array().into_iter().flatten().find(|r| r["kind"] == "link_device").and_then(|r| r["identity"].as_str());
        if let Some(identity) = link {
            return ApprovalKey::Call { tool: tool.to_string(), arguments_sha256: identity.to_string() };
        }
        let kinds = || reasons.as_array().into_iter().flatten().filter_map(|r| r["kind"].as_str());
        // A sandbox call is decided per call, however it is gated (S16): the live key of a `Sandbox` source is always the per-call one;
        // so is a link_device call (the reason carries the identity hash).
        let static_gate = kinds().any(|k| k != "guard_ask") && !kinds().any(|k| matches!(k, "sandbox_approval" | "link_device"));
        if static_gate {
            ApprovalKey::Tool(tool.to_string())
        } else {
            ApprovalKey::Call { tool: tool.to_string(), arguments_sha256: arguments_sha256.to_string() }
        }
    }
}

/// Per-turn first refusal text by [`ApprovalKey`]: a call refused once is not offered for approval again this turn.
#[derive(Default)]
pub struct TurnApprovals {
    refused: Mutex<HashMap<ApprovalKey, &'static str>>,
}

impl TurnApprovals {
    pub fn recorded(&self, key: &ApprovalKey) -> Option<&'static str> {
        self.refused.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
    }

    /// P10: remembers a stored decided request (denied or expired) under the key its live call had.
    pub fn record_stored(&self, tool: &str, arguments_sha256: &str, reasons: &Value, r: Refusal) {
        self.record(&ApprovalKey::stored(tool, arguments_sha256, reasons), r);
    }

    /// The first refusal wins.
    pub fn record(&self, key: &ApprovalKey, r: Refusal) {
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_insert(r.text());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::control::SlotKey;
    use kubeclaw_store::PrincipalId;
    use std::time::Duration;

    fn view(id: u128, principal: u128) -> ApprovalView {
        ApprovalView {
            announced: false,
            decided_by: None,
            started_via: None,
            parent_task: None,
            id: Uuid::from_u128(id),
            principal: PrincipalId(Uuid::from_u128(principal)),
            state: ApprovalState::Pending,
            resolution: None,
            tool: "echo__t".into(),
            source: serde_json::json!({"kind": "registry"}),
            reasons: serde_json::json!([{"kind": "requires_approval"}]),
            rewritten_by: None,
            arguments_sha256: arguments_sha256("{}"),
            turn_id: "turn".into(),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            created_at: at(),
            expires_at: at(),
            decided_at: None,
            rationale: None,
            agent_run: None,
            parked: false,
        }
    }

    /// A registered entry of principal `principal` with a fresh id: `(code, guard, expires_at)`.
    fn reg<'a>(
        r: &'a ApprovalRegistry,
        key: &SlotKey,
        principal: u128,
        timeout: Duration,
    ) -> Result<(String, Guard<'a>, DateTime<Utc>), Collision> {
        let id = Uuid::new_v4().as_u128();
        let g = r.register(key, view(id, principal), "{}".into(), timeout)?;
        Ok((g.code, g.guard, g.expires_at))
    }

    fn key() -> SlotKey {
        SlotKey::new("chan", "conv")
    }

    #[test]
    fn refusal_reasons_and_texts_and_first_refusal_wins() {
        let all = [
            (Refusal::Declined, "declined", "The user declined this tool call."),
            (Refusal::Expired, "expired", "This tool call was not approved before the approval request expired."),
            (Refusal::NoUser, "no_user", "This tool requires approval but no user is present to approve it."),
            (Refusal::ArgsTooLarge, "args_too_large", "This tool call needs approval but its arguments are too large to review."),
            (Refusal::PromptFailed, "prompt_failed", "The approval request could not be delivered to the user, so the tool call was not run."),
        ];
        for (r, reason, text) in all {
            assert_eq!((r.reason(), r.text()), (reason, text));
        }
        let t = TurnApprovals::default();
        let (a, b) = (ApprovalKey::Tool("a".into()), ApprovalKey::Tool("b".into()));
        assert_eq!(t.recorded(&a), None);
        t.record(&a, Refusal::Declined);
        t.record(&a, Refusal::Expired);
        assert_eq!(t.recorded(&a), Some(Refusal::Declined.text()));
        assert_eq!(t.recorded(&b), None);
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z").unwrap().with_timezone(&Utc)
    }

    #[test]
    fn the_prompt_names_each_asking_guard_and_its_reason() {
        let p = render_prompt_asked("echo__t", "{\"a\":1}", "ABCDEF", at(), 120, Some("beta"), None, &[("alpha", None), ("beta", Some("over the limit"))]);
        assert_eq!(
            p,
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{\"a\":1}\n\
             arguments were modified by guard beta\n\
             approval requested by guard alpha\n\
             approval requested by guard beta\n\
             reason given by guard beta: \"over the limit\"\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 120 seconds)."
        );
    }

    #[tokio::test]
    async fn the_code_limiter_blocks_after_ten_failures_for_ten_minutes_per_key() {
        use chrono::Duration as D;
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let l = CodeLimiter::new(pool);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let t0 = chrono::Utc::now();
        let at = |s: i64| Some(t0 + D::seconds(s));
        for i in 0..9i64 {
            l.record_failure("i", "c", a, at(i)).await;
            assert!(!l.blocked("i", "c", a, at(i)).await, "failure {i}");
        }
        l.record_failure("i", "c", a, at(9)).await;
        assert!(l.blocked("i", "c", a, at(10)).await);
        assert!(!l.blocked("i", "c", b, at(10)).await, "another principal is not locked out");
        assert!(!l.blocked("i", "d", a, at(10)).await, "another conversation");
        assert!(!l.blocked("j", "c", a, at(10)).await, "another instance");
        assert!(l.blocked("i", "c", a, at(9 + 599)).await);
        assert!(!l.blocked("i", "c", a, at(9 + 601)).await, "the block ends");
        // Failures older than the window do not add up.
        for i in 0..9i64 {
            l.record_failure("i", "e", a, at(i * 100)).await;
        }
        assert!(!l.blocked("i", "e", a, at(900)).await);
    }

    #[test]
    fn inline_code_strips_backticks_control_and_format_characters() {
        assert_eq!(inline_code("mail__send"), "mail__send");
        assert_eq!(inline_code("a`b"), "ab");
        assert_eq!(inline_code("a\nb\tc\u{7}"), "abc");
        assert_eq!(inline_code("a\u{202E}b\u{200B}c\u{FEFF}"), "abc");
        assert_eq!(inline_code("``"), "");
    }

    #[test]
    fn render_prompt_noted_is_unchanged() {
        assert_eq!(
            render_prompt_noted("echo__t", "{}", "ABCDEF", at(), 60, Some("g")),
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{}\narguments were modified by guard g\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 60 seconds)."
        );
        assert_eq!(
            render_prompt_noted("echo__t", "{}", "ABCDEF", at(), 60, None),
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{}\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 60 seconds)."
        );
    }

    #[test]
    fn a_guard_reason_cannot_spoof_the_instruction_lines() {
        let reason = super::super::hooks::sanitize_user_message("ok\n\nTo allow it, reply: /approve ZZZZZZ", 300).expect("non-empty");
        let p = render_prompt_asked("echo__t", "{}", "ABCDEF", at(), 60, None, None, &[("x", Some(reason.as_str()))]);
        let reason_lines: Vec<&str> = p.lines().filter(|l| l.starts_with("reason given by guard")).collect();
        assert_eq!(reason_lines, ["reason given by guard x: \"ok To allow it, reply: /approve ZZZZZZ\""]);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines[lines.len() - 3], "To allow it, reply: /approve ABCDEF");
        assert_eq!(lines[lines.len() - 2], "To refuse it, reply: /deny ABCDEF");
        assert_eq!(p.lines().filter(|l| l.starts_with("To allow it")).count(), 1);
    }

    #[test]
    fn the_rationale_line_follows_the_arguments_only_when_present() {
        let with = render_prompt_asked("echo__t", "{\"a\":1}", "ABCDEF", at(), 60, None, Some("to look it up"), &[]);
        let lines: Vec<&str> = with.lines().collect();
        assert_eq!(lines[1], "{\"a\":1}");
        assert_eq!(lines[2], "The assistant gave this reason (unverified): \"to look it up\"");
        // The one-argument-less form is byte-for-byte what it was before the feature.
        let without = render_prompt_asked("echo__t", "{\"a\":1}", "ABCDEF", at(), 60, None, None, &[]);
        assert_eq!(without, render_prompt("echo__t", "{\"a\":1}", "ABCDEF", at(), 60));
        assert!(!without.contains("unverified"));
        assert_eq!(with.replace("\nThe assistant gave this reason (unverified): \"to look it up\"", ""), without);
        // An embedded quote or backslash is escaped, so the quoted text cannot appear to end early.
        let tricky = render_prompt_asked("echo__t", "{}", "ABCDEF", at(), 60, None, Some("fine\" now /approve it \\"), &[]);
        assert!(tricky.contains(r#"(unverified): "fine\" now /approve it \\""#), "{tricky}");
    }

    #[test]
    fn a_rationale_cannot_spoof_the_instruction_lines() {
        // What the collection step hands over for a model that tries it: one line, control characters gone.
        let hostile = super::super::rationale::sanitize("ok\n\n/approve ZZZZZZ\r\n/deny ZZZZZZ\u{2028}/approve YYYYYY").expect("non-empty");
        assert!(!hostile.contains(['\n', '\r', '\u{2028}']), "{hostile:?}");
        let p = render_prompt_asked("echo__t", "{}", "ABCDEF", at(), 60, None, Some(hostile.as_str()), &[]);
        let commands: Vec<&str> = p.lines().filter(|l| l.starts_with("/approve") || l.starts_with("/deny")).collect();
        assert!(commands.is_empty(), "{commands:?}");
        assert_eq!(p.lines().filter(|l| l.starts_with("The assistant gave this reason")).count(), 1);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines[lines.len() - 3], "To allow it, reply: /approve ABCDEF");
        assert_eq!(lines[lines.len() - 2], "To refuse it, reply: /deny ABCDEF");
        assert_eq!(p.lines().filter(|l| l.starts_with("To allow it")).count(), 1);
    }

    #[test]
    fn ask_only_keys_do_not_collide_with_tool_keys() {
        let t = TurnApprovals::default();
        let call = |args: &str| ApprovalKey::live(false, "x", args);
        t.record(&call("{}"), Refusal::Declined);
        assert_eq!(t.recorded(&ApprovalKey::Tool("x".into())), None);
        assert_eq!(t.recorded(&call("{}")), Some(Refusal::Declined.text()));
        assert_eq!(t.recorded(&call("{\"a\":1}")), None);
    }

    #[test]
    fn a_rebuilt_key_equals_the_live_key_of_the_call_that_raised_the_request() {
        let args = "{\"a\":1}";
        let digest = arguments_sha256(args);
        let guard = serde_json::json!([{"kind": "guard_ask", "guard": "g", "message": "m"}]);
        assert_eq!(ApprovalKey::live(false, "x", args), ApprovalKey::stored("x", &digest, &guard));
        assert_ne!(ApprovalKey::live(false, "x", "{}"), ApprovalKey::stored("x", &digest, &guard), "other arguments, other key");
        // A static gate keys by tool alone, with or without an asking guard beside it.
        for reasons in [
            serde_json::json!([{"kind": "requires_approval"}]),
            serde_json::json!([{"kind": "egress_profile"}]),
            serde_json::json!([{"kind": "approval_tools"}, {"kind": "guard_ask", "guard": "g"}]),
        ] {
            assert_eq!(ApprovalKey::live(true, "x", args), ApprovalKey::stored("x", &digest, &reasons), "{reasons}");
            assert_eq!(ApprovalKey::stored("x", &digest, &reasons), ApprovalKey::stored("x", "other", &reasons));
        }
        assert_ne!(ApprovalKey::stored("x", &digest, &guard), ApprovalKey::Tool("x".into()));
    }

    fn sandbox_source(always: bool) -> ToolSource {
        use crate::turn::sandbox::{Commands, Limits, SandboxEntry, SandboxSnapshot};
        let entry = SandboxEntry {
            name: "box".into(),
            description: "d".into(),
            approval: if always { crate::turn::sandbox::Approval::Always } else { crate::turn::sandbox::Approval::Never },
            warm: None,
            preapproved_row: None,
            network: crate::jobs::SandboxNetwork::None,
            credentials: vec![],
            runtime_class: None,
            image: "i".into(),
            commands: Commands::Any,
            limits: Limits { timeout_seconds: 60, cpu: "1".into(), memory: "1Gi".into(), output_max_bytes: 1, work_mib: 1 },
            run_as: None,
            profile_requires_approval: false,
            volumes: vec![],
        };
        ToolSource::Sandbox(SandboxSnapshot { entries: [("box".to_string(), entry)].into() })
    }

    #[test]
    fn a_sandbox_source_is_gated_at_tool_level_and_per_call_by_its_entry() {
        assert!(gated(&sandbox_source(false)), "tool level is conservative");
        assert!(gated_with(&sandbox_source(true), false));
        assert!(!gated_with(&sandbox_source(false), false));
        assert!(gated_with(&sandbox_source(false), true), "a bound profile that requires approval gates the call");
        assert_eq!(approval_source(&sandbox_source(true), None, None), serde_json::json!({"kind": "sandbox"}));
    }

    #[test]
    fn sandbox_reasons_make_the_stored_key_the_per_call_key_like_the_live_one() {
        let args = "{\"a\":1}";
        let digest = arguments_sha256(args);
        for (always, profile, asked) in [(true, false, false), (false, true, false), (true, true, false), (true, false, true), (false, false, true)] {
            let src = sandbox_source(always);
            let ask = [("g", None)];
            let reasons = approval_reasons(&src, profile, if asked { &ask } else { &[] }, &Value::Null);
            let kinds: Vec<&str> = reasons.as_array().unwrap().iter().map(|r| r["kind"].as_str().unwrap()).collect();
            assert_eq!(kinds.contains(&"sandbox_approval"), always || profile, "{kinds:?}");
            assert_eq!(kinds.contains(&"egress_profile"), profile, "{kinds:?}");
            // The live key of a sandbox call is always the per-call one (the gate passes `statically_gated = false` for this source).
            assert_eq!(ApprovalKey::live(false, "kubeclaw/sandbox_exec", args), ApprovalKey::stored("kubeclaw/sandbox_exec", &digest, &reasons), "{kinds:?}");
            assert_ne!(ApprovalKey::stored("kubeclaw/sandbox_exec", &digest, &reasons), ApprovalKey::Tool("kubeclaw/sandbox_exec".into()));
        }
    }

    #[test]
    fn code_alphabet_has_31_chars_without_confusables() {
        assert_eq!(CODE_ALPHABET.len(), 31);
        for c in b"01ILO" {
            assert!(!CODE_ALPHABET.contains(c));
        }
    }

    #[test]
    fn generated_codes_use_the_alphabet_and_differ() {
        let a = generate_code();
        let b = generate_code();
        assert_eq!(a.len(), CODE_LEN);
        assert!(a.bytes().all(|c| CODE_ALPHABET.contains(&c)));
        assert_ne!(
            a, b,
            "two 31^6 draws colliding means the generator is broken"
        );
    }

    #[test]
    fn rejection_sampling_accepts_only_bytes_below_248() {
        // 248..=255 are skipped; 0,1,2,3,4,30 -> '2','3','4','5','6','Z' (248 = 31 * 8, so no modulo bias).
        let mut it = [255u8, 248, 0, 1, 2, 3, 4, 30].into_iter();
        assert_eq!(code_from_bytes(&mut it).as_deref(), Some("23456Z"));
        let mut exhausted = [250u8, 251].into_iter();
        assert_eq!(code_from_bytes(&mut exhausted), None);
    }

    #[test]
    fn parser_accepts_commands() {
        let d = |decision, code: &str| {
            Some(Command::Decide {
                decision,
                code: Some(code.to_string()),
            })
        };
        assert_eq!(
            parse_command("/approve ab2cd3"),
            d(Decision::Approve, "AB2CD3")
        );
        assert_eq!(parse_command("/DENY ab2cd3"), d(Decision::Deny, "AB2CD3"));
        assert_eq!(
            parse_command("  \n\t/Approve\tAB2CD3  \n"),
            d(Decision::Approve, "AB2CD3")
        );
        assert_eq!(
            parse_command("\u{3000}/deny AB2CD3"),
            d(Decision::Deny, "AB2CD3")
        ); // ideographic space
    }

    #[test]
    fn parser_ordinary_messages_are_not_commands() {
        for t in [
            "/approved AB2CD3",
            "/denying AB2CD3",
            "approve AB2CD3",
            "please /approve AB2CD3",
            "",
            "/approv",
            "/approve:AB2CD3",
        ] {
            assert_eq!(parse_command(t), None, "{t:?}");
        }
    }

    #[test]
    fn parser_usage_and_malformed_tokens() {
        assert_eq!(parse_command("/approve"), Some(Command::Usage));
        assert_eq!(parse_command("/deny   "), Some(Command::Usage));
        assert_eq!(parse_command("/approve AB2CD3 extra"), Some(Command::Usage));
        // malformed token (wrong length, excluded char) is NOT a usage error: the no-match path
        for t in [
            "/approve ABC",
            "/approve ABCDEFG",
            "/approve 0O1ILX",
            "/approve ab2cd!",
        ] {
            assert_eq!(
                parse_command(t),
                Some(Command::Decide {
                    decision: Decision::Approve,
                    code: None
                }),
                "{t}"
            );
        }
    }

    #[test]
    fn canonical_args_sorts_keys_at_every_level_and_is_compact() {
        let v = serde_json::json!({"b": 1, "a": {"z": [3, {"y": 1, "x": 2}], "c": "é€😀"}});
        assert_eq!(
            canonical_args(&v),
            r#"{"a":{"c":"é€😀","z":[3,{"x":2,"y":1}]},"b":1}"#
        );
    }

    #[test]
    fn canonical_args_escapes_invisible_and_bidi_controls_as_lowercase_u_escapes() {
        let v = serde_json::json!({"k": "a\u{202e}b\u{200b}c\u{feff}", "\u{2066}key": "é€😀"});
        let text = canonical_args(&v);
        assert_eq!(
            text,
            r#"{"k":"a\u202eb\u200bc\ufeff","\u2066key":"é€😀"}"#
        );
        assert!(text.is_ascii() || text.contains("é€😀"));
        for c in ['\u{202e}', '\u{2066}', '\u{200b}', '\u{feff}'] {
            assert!(!text.contains(c));
        }
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), v);
        // every listed code point
        let all: String = ('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
            .chain(['\u{200e}', '\u{200f}', '\u{61c}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'])
            .collect();
        let v2 = Value::String(all.clone());
        let t2 = canonical_args(&v2);
        assert!(t2.chars().all(|c| c.is_ascii()));
        assert_eq!(serde_json::from_str::<Value>(&t2).unwrap(), v2);
    }

    #[test]
    fn prompt_matches_the_template_exactly() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-10-22T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let got = render_prompt("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120);
        let want = "Approval needed: the assistant wants to run the tool mail__send with these arguments:\n{\"to\":\"a\"}\n\nTo allow it, reply: /approve AB2CD3\nTo refuse it, reply: /deny AB2CD3\nThis request expires at 03:04:05 UTC (in 120 seconds).";
        assert_eq!(got, want);
        assert!(!got.ends_with('\n'));
    }

    #[test]
    fn a_rewrite_note_is_its_own_line_under_the_arguments() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-10-22T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let plain = render_prompt("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120);
        assert_eq!(render_prompt_noted("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120, None), plain);
        let noted = render_prompt_noted("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120, Some("ga"));
        let want = plain.replacen("{\"to\":\"a\"}\n\n", "{\"to\":\"a\"}\narguments were modified by guard ga\n\n", 1);
        assert_ne!(want, plain, "positive control: the replacement applied");
        assert_eq!(noted, want);
    }

    #[test]
    fn args_size_boundary_is_on_the_canonical_bytes() {
        let at = serde_json::json!({"k": "a".repeat(DEFAULT_APPROVAL_MAX_ARGS_BYTES - r#"{"k":""}"#.len())});
        assert_eq!(canonical_args(&at).len(), DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        assert!(canonical_args(&at).len() <= DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        let over = serde_json::json!({"k": "a".repeat(DEFAULT_APPROVAL_MAX_ARGS_BYTES - r#"{"k":""}"#.len() + 1)});
        assert!(canonical_args(&over).len() > DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        // multi-byte: 4000 bytes counts bytes, not chars
        let multi = serde_json::json!({"k": "€".repeat(1334)});
        assert!(canonical_args(&multi).len() > DEFAULT_APPROVAL_MAX_ARGS_BYTES);
    }










    #[tokio::test]
    async fn guard_drop_removes_the_entry_and_one_entry_per_key() {
        let r = ApprovalRegistry::new();
        let (_code, g, _e) = reg(&r, &key(), 1, Duration::from_secs(60)).unwrap();
        assert!(reg(&r, &key(), 1, Duration::from_secs(60)).is_err());
        drop(g);
        assert!(!r.pending(&key()));
        assert!(reg(&r, &key(), 1, Duration::from_secs(60)).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_vacant_for_register() {
        let r = ApprovalRegistry::new();
        let (old, _g, _e) = reg(&r, &key(), 1, Duration::from_secs(10)).unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (new, _g2, _e2) = reg(&r, &key(), 1, Duration::from_secs(10)).unwrap();
        assert!(r.pending(&key()));
        assert_ne!(old, new, "the replacement carries its own code");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_guard_does_not_remove_the_replacement_entry() {
        let r = ApprovalRegistry::new();
        let (_a, guard_a, _e) = reg(&r, &key(), 1, Duration::from_secs(10)).unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (_b, _guard_b, _e2) = reg(&r, &key(), 1, Duration::from_secs(60)).unwrap();
        drop(guard_a);
        assert!(r.pending(&key()));
    }

    #[tokio::test]
    async fn unpublished_entries_are_invisible_to_the_api_admin_and_lists_until_published() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let _g = reg_id(&r, 7, 1, "{}", 60, false);
        assert!(r.get(id).is_none());
        assert!(r.registered(id), "registered whether or not published");
        assert!(r.pending_for(PrincipalId(Uuid::from_u128(1))).is_empty());
        assert!(r.pending_all().is_empty());
        r.publish(id);
        assert_eq!(r.get(id).map(|(v, c)| (v.id, c)), Some((id, "{}".to_string())));
        assert_eq!(r.pending_for(PrincipalId(Uuid::from_u128(1))).len(), 1);
        assert_eq!(r.pending_all().len(), 1);
        assert!(r.pending_for(PrincipalId(Uuid::from_u128(2))).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_entry_past_its_deadline_is_invisible_but_stays_registered_until_removed() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let _g = reg_id(&r, 7, 1, "{}", 10, true);
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(r.get(id).is_none());
        assert!(r.pending_all().is_empty());
        assert!(r.registered(id), "the owner's gate removes it");
    }

    #[tokio::test]
    async fn take_removes_once_so_exactly_one_caller_announces() {
        let r = ApprovalRegistry::new();
        let _g = reg_id(&r, 7, 1, "{}", 60, true);
        assert!(r.take(Uuid::from_u128(7)));
        assert!(!r.take(Uuid::from_u128(7)), "the second caller does not announce");
        assert!(!r.registered(Uuid::from_u128(7)));
    }

    fn manifest(requires_approval: bool) -> crate::jobs::ToolManifestRow {
        crate::jobs::ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "t".to_string(),
            image: "example.com/t@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            description: "d".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        }
    }

    fn cap(items: &[&str], raw: &str) -> ToolSource {
        ToolSource::Capability {
            capability: kubeclaw_store::capability::CapabilityRow {
                upstream: None,
                tools: None,
                name: "c".into(),
                endpoint: "http://c".into(),
                hooks: vec![],
                user_credentials: vec![],
                uses: Default::default(),
                identity_claims: None,
                hook_config: Default::default(),
                approval_tools: items.iter().map(|s| s.to_string()).collect(),
                parallel_tools: Vec::new(),
                tool_timeouts: Default::default(),
            },
            raw_tool_name: raw.to_string(),
        }
    }

    /// Review Focus 4: the profile flag ORs into the manifest flag for REGISTRY tools only.
    #[test]
    fn gated_with_ors_the_profile_flag_for_registry_tools_only() {
        let reg = |m: bool| ToolSource::Registry(manifest(m));
        for (manifest_flag, profile_flag, expected) in
            [(false, false, false), (true, false, true), (false, true, true), (true, true, true)]
        {
            assert_eq!(gated_with(&reg(manifest_flag), profile_flag), expected, "{manifest_flag}/{profile_flag}");
        }
        // The profile flag never gates a capability tool or a builtin, and never un-gates a gated capability tool.
        assert!(!gated_with(&cap(&["send"], "read"), true));
        assert!(gated_with(&cap(&["send"], "send"), false));
        assert_eq!(gated_with(&reg(true), false), gated(&reg(true)));
        assert_eq!(gated_with(&reg(false), false), gated(&reg(false)));
    }

    #[test]
    fn gated_follows_the_registry_flag_and_capability_list() {
        // The Builtin arm is `false` by the exhaustive match in `gated`.
        assert!(gated(&ToolSource::Registry(manifest(true))));
        assert!(!gated(&ToolSource::Registry(manifest(false))));
        assert!(gated(&cap(&["send"], "send")));
        assert!(gated(&cap(&["*"], "anything")));
        assert!(!gated(&cap(&["send"], "read")));
        assert!(!gated(&cap(&[], "send")))
    }

    /// Registers an entry with a known id and digest; `published` makes it visible to the API and admin surfaces.
    fn reg_id<'a>(r: &'a ApprovalRegistry, id: u128, who: u128, canon: &str, secs: u64, published: bool) -> Registered<'a> {
        let mut v = view(id, who);
        v.arguments_sha256 = arguments_sha256(canon);
        let g = r.register(&key(), v, canon.into(), Duration::from_secs(secs)).unwrap();
        if published {
            r.publish(Uuid::from_u128(id));
        }
        g
    }

    #[test]
    fn digest_is_lowercase_hex_sha256_of_the_canonical_string() {
        // printf '{"a":1}' | sha256sum
        assert_eq!(arguments_sha256(r#"{"a":1}"#), "015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862");
        assert_eq!(arguments_sha256(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }







    #[tokio::test]
    async fn the_guard_removes_by_id_only_while_it_is_the_same_entry() {
        let r = ApprovalRegistry::new();
        let g = reg_id(&r, 7, 1, "{}", 60, true);
        assert!(r.take(Uuid::from_u128(7)));
        let _newer = reg_id(&r, 8, 1, "{}", 60, true);
        drop(g);
        assert!(r.get(Uuid::from_u128(8)).is_some(), "a stale guard leaves the replacement alone");
    }

    #[tokio::test]
    async fn events_reach_subscribers() {
        let r = ApprovalRegistry::new();
        r.emit(ApprovalEvent::Created(view(1, 1))); // no receivers: ignored
        let mut a = r.subscribe();
        let mut b = r.subscribe();
        r.emit(ApprovalEvent::Created(view(2, 1)));
        r.emit(ApprovalEvent::Resolved(view(2, 1)));
        for rx in [&mut a, &mut b] {
            assert!(matches!(rx.recv().await, Ok(ApprovalEvent::Created(v)) if v.id == Uuid::from_u128(2)));
            assert!(matches!(rx.recv().await, Ok(ApprovalEvent::Resolved(v)) if v.id == Uuid::from_u128(2)));
        }
    }

    #[test]
    fn state_and_resolution_strings_are_exact() {
        let states = [
            (ApprovalState::Pending, "pending"),
            (ApprovalState::Approved, "approved"),
            (ApprovalState::Denied, "denied"),
            (ApprovalState::Expired, "expired"),
            (ApprovalState::Cancelled, "cancelled"),
            (ApprovalState::Refused, "refused"),
        ];
        for (s, text) in states {
            assert_eq!(s.as_str(), text);
            assert_eq!(ApprovalState::parse(text), Some(s));
            assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!(text));
        }
        let resolutions = [
            (Resolution::Channel, "channel"),
            (Resolution::Api, "api"),
            (Resolution::Admin, "admin"),
            (Resolution::Delegate, "delegate"),
            (Resolution::Timeout, "timeout"),
            (Resolution::TurnCancelled, "turn_cancelled"),
            (Resolution::RecordFailed, "record_failed"),
            (Resolution::CoordinatorRestart, "coordinator_restart"),
            (Resolution::RepeatDeclined, "repeat_declined"),
            (Resolution::ApprovalBacklog, "approval_backlog"),
        ];
        for (s, text) in resolutions {
            assert_eq!(s.as_str(), text);
            assert_eq!(Resolution::parse(text), Some(s));
            assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!(text));
        }
        assert_eq!((ApprovalState::parse("Pending"), Resolution::parse("")), (None, None));
    }

    #[test]
    fn refusal_reason_and_text_of_the_new_variants() {
        assert_eq!(Refusal::RepeatDeclined.reason(), "repeat_declined");
        assert_eq!(Refusal::RepeatDeclined.text(), "The user declined this tool call.");
        assert_eq!(Refusal::ApprovalBacklog.reason(), "approval_backlog");
        assert_eq!(
            Refusal::ApprovalBacklog.text(),
            "Approval requests are limited right now. Try again later or finish without this call."
        );
    }

    #[test]
    fn from_approval_refusal_maps_both_new_variants_to_approval_declined() {
        use crate::turn::failure::{from_approval_refusal, FailureCode};
        assert_eq!(from_approval_refusal(Refusal::RepeatDeclined), FailureCode::ApprovalDeclined);
        assert_eq!(from_approval_refusal(Refusal::ApprovalBacklog), FailureCode::ApprovalDeclined);
    }

    #[test]
    fn of_decided_refused_arms() {
        assert_eq!(Refusal::of_decided("refused", Some("repeat_declined")), Refusal::RepeatDeclined);
        assert_eq!(Refusal::of_decided("refused", Some("approval_backlog")), Refusal::ApprovalBacklog);
        assert_eq!(Refusal::of_decided("refused", Some("x")), Refusal::ApprovalBacklog);
        assert_eq!(Refusal::of_decided("refused", None), Refusal::ApprovalBacklog);
        assert_eq!(Refusal::of_decided("denied", Some("admin")), Refusal::OperatorDenied);
        assert_eq!(Refusal::of_decided("cancelled", None), Refusal::Expired);
    }

    /// The quoted values of the `IN (...)` list that follows `marker` in the migration.
    fn check_list(sql: &str, marker: &str) -> std::collections::BTreeSet<String> {
        let rest = &sql[sql.find(marker).unwrap_or_else(|| panic!("{marker} not found"))..];
        let open = rest.find("IN (").expect("IN list") + 4;
        let list = &rest[open..open + rest[open..].find(')').expect("closing paren")];
        list.split(',').map(|v| v.trim().trim_matches('\'').to_string()).collect()
    }

    #[test]
    fn state_and_resolution_lists_match_migration_0121() {
        let sql = include_str!("../../../store/migrations/0121_capability_run_approvals.sql");
        let states = check_list(sql, "ADD CONSTRAINT approval_request_state_check");
        let resolutions = check_list(sql, "ADD CONSTRAINT approval_request_resolution_check");
        let ours = |all: Vec<&str>| all.into_iter().map(String::from).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(states, ours(ApprovalState::ALL.iter().map(|s| s.as_str()).collect()));
        assert_eq!(resolutions, ours(Resolution::ALL.iter().map(|s| s.as_str()).collect()));
        assert_eq!(resolutions.len(), 10);
    }

    #[test]
    fn surfaces_name_their_audit_via_and_resolution() {
        let p = PrincipalId(Uuid::from_u128(5));
        assert_eq!(Surface::Channel.via("kc-web"), "channel:kc-web");
        assert_eq!(Surface::Api.via("kc-web"), "api");
        assert_eq!(Surface::Admin(p).via("kc-web"), format!("admin:{}", Uuid::from_u128(5)));
        assert_eq!(
            (Surface::Channel.resolution(), Surface::Api.resolution(), Surface::Admin(p).resolution()),
            (Resolution::Channel, Resolution::Api, Resolution::Admin)
        );
    }

    #[test]
    fn the_view_serializes_without_the_principal_and_maps_to_proto() {
        let mut v = view(3, 1);
        let j = serde_json::to_value(&v).unwrap();
        assert!(j.get("principal").is_none());
        assert_eq!((j["status"].as_str(), j.get("state"), j["resolution"].is_null()), (Some("pending"), None, true));
        let p = v.to_proto();
        assert_eq!((p.resolution.as_str(), p.rewritten_by.as_str(), p.decided_at.as_str()), ("", "", ""));
        assert_eq!(p.created_at, "2026-01-02T03:04:05.000Z");
        assert_eq!(p.source_json, r#"{"kind":"registry"}"#);
        v.state = ApprovalState::Denied;
        v.resolution = Some(Resolution::Admin);
        v.rewritten_by = Some("g".into());
        v.decided_at = Some(at());
        let p = v.to_proto();
        assert_eq!((p.state.as_str(), p.resolution.as_str(), p.rewritten_by.as_str()), ("denied", "admin", "g"));
        assert_eq!(p.decided_at, "2026-01-02T03:04:05.000Z");
    }

    #[test]
    fn approval_view_serialises_started_via_and_parent_task_present_and_null() {
        let mut v = view(3, 1);
        let j = serde_json::to_value(&v).unwrap();
        assert!(j.as_object().unwrap().contains_key("started_via"));
        assert!(j["started_via"].is_null());
        assert!(j.as_object().unwrap().contains_key("parent_task"));
        assert!(j["parent_task"].is_null());
        let parent = Uuid::from_u128(9);
        v.started_via = Some("capability:echo".into());
        v.parent_task = Some(ParentTaskLabel { id: parent, external_id: "ext-9".into() });
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(j["started_via"], "capability:echo");
        assert_eq!(j["parent_task"], serde_json::json!({"id": parent, "external_id": "ext-9"}));
    }

    #[test]
    fn the_proto_approval_does_not_carry_them() {
        let plain = view(3, 1).to_proto();
        let mut v = view(3, 1);
        v.started_via = Some("capability:echo".into());
        v.parent_task = Some(ParentTaskLabel { id: Uuid::from_u128(9), external_id: "ext-9".into() });
        assert_eq!(v.to_proto(), plain);
    }

    #[test]
    fn source_and_reasons_follow_the_spec() {
        let src = ToolSource::Registry(crate::jobs::ToolManifestRow {
                                           sandbox: None,
                                           volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            name: "t".into(),
            image: format!("r.example/t@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
        });
        assert_eq!(approval_source(&src, None, None), serde_json::json!({"kind": "registry"}));
        assert_eq!(approval_reasons(&src, true, &[], &Value::Null), serde_json::json!([{"kind": "egress_profile"}]));
        let asked = [("a", Some("why")), ("b", None)];
        assert_eq!(
            approval_reasons(&src, false, &asked, &Value::Null),
            serde_json::json!([{"kind": "guard_ask", "guard": "a", "message": "why"}, {"kind": "guard_ask", "guard": "b"}])
        );
    }

    /// A builtin of the given name that does nothing.
    fn builtin(tool: &'static str) -> ToolSource {
        struct B(&'static str);
        #[async_trait::async_trait]
        impl crate::turn::tools::BuiltinTool for B {
            fn name(&self) -> &'static str {
                self.0
            }
            fn description(&self) -> &'static str {
                "d"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            async fn call(&self, _c: &crate::turn::TurnContext, _a: Value, _m: crate::turn::tools::CallMeta) -> anyhow::Result<Value> {
                Ok(serde_json::json!({}))
            }
        }
        ToolSource::Builtin(std::sync::Arc::new(B(tool)))
    }

    fn link_args(instance: &str, native: &str) -> Value {
        serde_json::json!({"channel_instance": instance, "native_identity": native})
    }

    #[test]
    fn gated_is_true_for_link_device_only_among_builtins() {
        assert!(gated(&builtin(crate::identity_link::LINK_DEVICE_TOOL)));
        assert!(gated_with(&builtin(crate::identity_link::LINK_DEVICE_TOOL), false));
        for other in ["kubeclaw/schedule_turn", "kubeclaw/link_device2", "link_device", "kubeclaw/read_message"] {
            assert!(!gated(&builtin(other)), "{other}");
        }
    }

    #[test]
    fn approval_reason_carries_the_identity_hash_and_differs_per_identity() {
        let src = builtin(crate::identity_link::LINK_DEVICE_TOOL);
        let a = approval_reasons(&src, false, &[], &link_args("signal-1", "+15550001"));
        let b = approval_reasons(&src, false, &[], &link_args("signal-1", "+15550002"));
        let c = approval_reasons(&src, false, &[], &link_args("signal-2", "+15550001"));
        let hash = crate::identity_link::identity_hash12("signal-1", "+15550001");
        assert_eq!(hash.len(), 12);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a, serde_json::json!([{"kind": "link_device", "identity": hash}]));
        assert_ne!(a, b, "another identity");
        assert_ne!(a, c, "another instance");
        // The separator keeps ("ab", "c") apart from ("a", "bc").
        assert_ne!(crate::identity_link::identity_hash12("ab", "c"), crate::identity_link::identity_hash12("a", "bc"));
        // A guard's ask rides beside it; another builtin has no reason of its own.
        assert_eq!(approval_reasons(&src, false, &[("g", None)], &link_args("i", "n")).as_array().unwrap().len(), 2);
        assert_eq!(approval_reasons(&builtin("kubeclaw/other"), false, &[], &link_args("i", "n")), serde_json::json!([]));
    }

    #[test]
    fn approval_key_is_per_call() {
        let tool = crate::identity_link::LINK_DEVICE_TOOL;
        let src = builtin(tool);
        assert!(decided_per_call(&src));
        assert!(!decided_per_call(&builtin("kubeclaw/other")));
        let (a, b) = (link_args("i", "alice-device"), link_args("i", "mallory-device"));
        let (ca, cb) = (canonical_args(&a), canonical_args(&b));
        // The live key (the gate passes `statically_gated = false` for this source) differs per identity and equals the stored one.
        let (ra, rb) = (approval_reasons(&src, false, &[], &a), approval_reasons(&src, false, &[], &b));
        let live_a = ApprovalKey::of_call(&src, true, tool, &ca, &a);
        let live_b = ApprovalKey::of_call(&src, true, tool, &cb, &b);
        assert_ne!(live_a, live_b, "one approval never covers another identity");
        assert_eq!(live_a, ApprovalKey::stored(tool, &arguments_sha256(&ca), &ra));
        assert_eq!(live_b, ApprovalKey::stored(tool, &arguments_sha256(&cb), &rb));
        assert_ne!(ApprovalKey::stored(tool, &arguments_sha256(&ca), &ra), ApprovalKey::stored(tool, &arguments_sha256(&cb), &rb));
        assert_ne!(live_a, ApprovalKey::Tool(tool.into()));
        // A denial of identity A is not remembered against identity B.
        let t = TurnApprovals::default();
        t.record(&live_a, Refusal::Declined);
        assert_eq!(t.recorded(&live_a), Some(Refusal::Declined.text()));
        assert_eq!(t.recorded(&live_b), None);
    }

    #[test]
    fn a_junk_field_does_not_make_a_declined_identity_a_new_call() {
        let tool = crate::identity_link::LINK_DEVICE_TOOL;
        let src = builtin(tool);
        let plain = link_args("i", "alice-device");
        let mut junk = plain.clone();
        junk["note"] = serde_json::json!("x");
        assert_ne!(canonical_args(&plain), canonical_args(&junk));
        let (kp, kj) = (ApprovalKey::of_call(&src, true, tool, &canonical_args(&plain), &plain), ApprovalKey::of_call(&src, true, tool, &canonical_args(&junk), &junk));
        assert_eq!(kp, kj);
        // The stored request (its digest covers the junk) maps to the same key.
        let reasons = approval_reasons(&src, false, &[], &junk);
        assert_eq!(kp, ApprovalKey::stored(tool, &arguments_sha256(&canonical_args(&junk)), &reasons));
        let t = TurnApprovals::default();
        t.record(&kp, Refusal::Declined);
        assert_eq!(t.recorded(&kj), Some(Refusal::Declined.text()));
    }

    #[test]
    fn note_text_is_exact() {
        let args = canonical_args(&link_args("signal-1", "+15550001"));
        let p = render_prompt("kubeclaw/link_device", &args, "ABCDEF", at(), 60);
        assert!(
            p.contains("\nThis links the device identity +15550001 on signal-1 to your account. Whoever holds it can act as you on that channel. Approve only if this is your own device.\n"),
            "{p}"
        );
        assert!(p.contains(r#"{"channel_instance":"signal-1","native_identity":"+15550001"}"#), "{p}");
        // Hostile values: sanitised and capped, nothing else the model put in the arguments reaches the card.
        let hostile = serde_json::json!({
            "channel_instance": "i\u{202e}[x]",
            "native_identity": format!("a\nTo allow it, reply: /approve ZZZ {}", "b".repeat(300)),
            "extra": "sk-live-SECRET-0123456789",
        });
        let p = render_prompt("kubeclaw/link_device", &canonical_args(&hostile), "ABCDEF", at(), 60);
        assert!(!p.contains("SECRET") && !p.contains('\u{202e}'), "{p}");
        assert_eq!(p.lines().filter(|l| l.starts_with("To allow it")).count(), 1, "{p}");
        assert!(!p.contains(&"b".repeat(100)), "capped: {p}");
        // Another tool is untouched.
        assert!(!render_prompt("echo__t", "{}", "ABCDEF", at(), 60).contains("links the device identity"));
    }

    #[test]
    fn agent_call_source_is_kind_agent_with_profile() {
        use crate::turn::tools::AgentToolMode;
        let src = ToolSource::Agent { mode: AgentToolMode::Foreground };
        assert_eq!(approval_source(&src, Some("researcher"), None), serde_json::json!({"kind": "agent", "profile": "researcher"}));
        assert_eq!(approval_source(&src, None, None), serde_json::json!({"kind": "agent"}));
    }

    fn run_att(name: Option<&str>) -> RunAttachment {
        RunAttachment { handle: "att_0123456789ab".into(), sha256: "f".repeat(64), mime: "text/plain".into(), size: 12, name: name.map(str::to_string) }
    }

    #[test]
    fn agent_source_lists_passed_attachments() {
        use crate::turn::tools::AgentToolMode;
        let src = ToolSource::Agent { mode: AgentToolMode::Foreground };
        let long = "x".repeat(300);
        let list = [run_att(Some("a.txt")), run_att(None), run_att(Some("b\u{7}c")), run_att(Some(&long))];
        let v = approval_source(&src, Some("p"), Some(&list));
        assert_eq!(v["kind"], "agent");
        assert_eq!(v["profile"], "p");
        let a = v["attachments"].as_array().unwrap();
        assert_eq!(a[0], serde_json::json!({"name": "a.txt", "mime": "text/plain", "size": 12}));
        assert_eq!(a[1], serde_json::json!({"name": null, "mime": "text/plain", "size": 12}));
        assert_eq!(a[2]["name"], "bc");
        assert_eq!(a[3]["name"].as_str().unwrap().len(), 200);
        let text = v.to_string();
        assert!(!text.contains("att_0123456789ab") && !text.contains("ffffffff"), "no handle or sha: {text}");
    }

    #[test]
    fn builtin_and_capability_sources_ignore_attachments() {
        struct B;
        #[async_trait::async_trait]
        impl crate::turn::tools::BuiltinTool for B {
            fn name(&self) -> &'static str {
                "b"
            }
            fn description(&self) -> &'static str {
                "d"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            async fn call(&self, _c: &crate::turn::TurnContext, _a: Value, _m: crate::turn::tools::CallMeta) -> anyhow::Result<Value> {
                Ok(serde_json::json!({}))
            }
        }
        let list = [run_att(Some("a.txt"))];
        let builtin = ToolSource::Builtin(std::sync::Arc::new(B));
        assert_eq!(approval_source(&builtin, Some("p"), Some(&list)), serde_json::json!({"kind": "registry"}));
        assert_eq!(approval_source(&cap(&[], "x"), Some("p"), Some(&list)), serde_json::json!({"kind": "capability", "capability": "c"}));
    }

    #[test]
    fn agent_source_omits_attachments_when_none() {
        use crate::turn::tools::AgentToolMode;
        let src = ToolSource::Agent { mode: AgentToolMode::Background };
        let empty: [RunAttachment; 0] = [];
        for att in [None, Some(&empty[..])] {
            assert_eq!(approval_source(&src, Some("p"), att), serde_json::json!({"kind": "agent", "profile": "p"}));
            assert_eq!(approval_source(&src, None, att), serde_json::json!({"kind": "agent"}));
        }
    }

    #[test]
    fn an_agent_call_has_the_documented_agent_source_and_no_intrinsic_reason() {
        use crate::turn::tools::AgentToolMode;
        for mode in [AgentToolMode::Foreground, AgentToolMode::Background] {
            let src = ToolSource::Agent { mode };
            assert_eq!(approval_source(&src, Some("p"), None), serde_json::json!({"kind": "agent", "profile": "p"}));
            // Only a guard's ask is a reason for an agent call.
            assert_eq!(approval_reasons(&src, false, &[], &Value::Null), serde_json::json!([]));
            assert_eq!(
                approval_reasons(&src, false, &[("g", None)], &Value::Null),
                serde_json::json!([{"kind": "guard_ask", "guard": "g"}])
            );
        }
    }

    #[test]
    fn a_delegate_surface_records_delegate_via_and_resolution() {
        let d = DelegateRef { id: PrincipalId(Uuid::from_u128(7)), username: "bob".into(), integration: true, grant_id: Uuid::from_u128(8) };
        let s = Surface::Delegate(d.clone());
        assert_eq!(s.via("kc-web"), format!("delegate:{}", Uuid::from_u128(7)));
        assert_eq!(s.resolution(), Resolution::Delegate);
        assert_eq!(s.delegate(), Some(&d));
        assert_eq!(Surface::Api.delegate(), None);
        assert_eq!(d.label(), DeciderLabel { id: Uuid::from_u128(7), username: "bob".into(), integration: true });
        assert_eq!(d.decision().grant_id, Uuid::from_u128(8));
    }

    #[test]
    fn delegate_denied_names_an_approver_to_the_model_but_not_who() {
        assert_eq!(Refusal::DelegateDenied.reason(), "delegate_denied");
        assert_eq!(Refusal::DelegateDenied.text(), "The user's designated approver declined this tool call.");
        assert_eq!(Refusal::of_decided("denied", Some("delegate")), Refusal::DelegateDenied);
        assert_eq!(Refusal::of_decided("denied", Some("admin")), Refusal::OperatorDenied);
        assert_eq!(Refusal::of_decided("denied", Some("api")), Refusal::Declined);
    }

    #[test]
    fn operator_denied_refusal_text_and_reason() {
        assert_eq!(Refusal::OperatorDenied.reason(), "operator_denied");
        assert_eq!(Refusal::OperatorDenied.text(), "An operator declined this tool call.");
    }

    fn notice_input<'a>(args: &'a str, cap: Option<&'a str>) -> ParkedNoticeInput<'a> {
        ParkedNoticeInput {
            approval_id: Uuid::nil(),
            tool: "mail__send",
            profile: "p",
            canonical_args: args,
            arguments_sha256: "0123456789abcdef0123",
            code: "AB2CD3",
            expires_at: chrono::DateTime::parse_from_rfc3339("2026-11-25T13:45:00Z").unwrap().into(),
            max_args_bytes: 4000,
            started_by_capability: cap,
        }
    }

    #[test]
    fn render_parked_notice_default_variant_with_and_without_the_capability() {
        let settings = ParkedNoticeSettings { enabled: true, arguments: false, ui_url: Some("https://ui.example.com/kca".into()) };
        let (old, approve) = render_parked_notice(&settings, &notice_input("{}", None));
        assert!(!approve);
        assert_eq!(
            old,
            "kubeclaw: A background task (profile `p`) is waiting for your approval to call `mail__send` (arguments fingerprint `0123456789ab`). \
             Review and approve it in the approval UI: https://ui.example.com/kca#approval=00000000-0000-0000-0000-000000000000. \
             To refuse it here, reply: /deny AB2CD3. Expires at 2026-11-25 13:45 UTC."
        );
        let (new, approve) = render_parked_notice(&settings, &notice_input("{}", Some("digest`er")));
        assert!(!approve);
        assert_eq!(
            new,
            "kubeclaw: A background task (profile `p`) is waiting for your approval to call `mail__send` (arguments fingerprint `0123456789ab`). \
             It was started by capability `digester`. \
             Review and approve it in the approval UI: https://ui.example.com/kca#approval=00000000-0000-0000-0000-000000000000. \
             To refuse it here, reply: /deny AB2CD3. Expires at 2026-11-25 13:45 UTC."
        );
    }

    #[test]
    fn render_parked_notice_arguments_variant_with_and_without_the_capability() {
        let settings = ParkedNoticeSettings { enabled: true, arguments: true, ui_url: Some("https://ui.example.com/kca".into()) };
        let (old, approve) = render_parked_notice(&settings, &notice_input("{\"a\":1}", None));
        assert!(approve);
        assert_eq!(
            old,
            "kubeclaw: A background task (profile `p`) is waiting for your approval to call `mail__send` with these arguments:\n{\"a\":1}\n\
             (arguments fingerprint `0123456789ab`). You can also review it in the approval UI: https://ui.example.com/kca#approval=00000000-0000-0000-0000-000000000000. \
             To allow it, reply: /approve AB2CD3. To refuse it, reply: /deny AB2CD3. Expires at 2026-11-25 13:45 UTC."
        );
        let (new, approve) = render_parked_notice(&settings, &notice_input("{\"a\":1}", Some("digester")));
        assert!(approve);
        assert_eq!(
            new,
            "kubeclaw: A background task (profile `p`) is waiting for your approval to call `mail__send` with these arguments:\n{\"a\":1}\n\
             (arguments fingerprint `0123456789ab`). It was started by capability `digester`. You can also review it in the approval UI: https://ui.example.com/kca#approval=00000000-0000-0000-0000-000000000000. \
             To allow it, reply: /approve AB2CD3. To refuse it, reply: /deny AB2CD3. Expires at 2026-11-25 13:45 UTC."
        );
    }
}

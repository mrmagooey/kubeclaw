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
use tokio::sync::{broadcast, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

use kubeclaw_store::agent_run::RunAttachment;
use kubeclaw_store::approval_request::ApprovalRow;
use kubeclaw_store::PrincipalId;

use crate::turn::control::{Owner, SlotKey};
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
    if settings.arguments && n.canonical_args.len() <= n.max_args_bytes {
        let review = link.map(|l| format!(" You can also review it in the approval UI: {l}.")).unwrap_or_default();
        let text = format!(
            "{head} with these arguments:\n{}\n(arguments fingerprint `{fingerprint}`).{review} To allow it, reply: /approve {}. To refuse it, reply: /deny {}. {expiry}",
            n.canonical_args, n.code, n.code
        );
        return (text, true);
    }
    let ui = link.map(|l| format!(": {l}")).unwrap_or_default();
    let text = format!(
        "{head} (arguments fingerprint `{fingerprint}`). Review and approve it in the approval UI{ui}. To refuse it here, reply: /deny {}. {expiry}",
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

/// Whether a call to a tool of this source needs approval (spec 4.1). Builtins and hooks are never gated.
pub fn gated(source: &ToolSource) -> bool {
    match source {
        ToolSource::Registry(m) => m.requires_approval,
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => capability.approval_gated(raw_tool_name),
        ToolSource::Builtin(_) => false,
        // The outer call is never gated (profile authorization is its gate); a run's inner calls exclude every gated tool (Q6/Q7).
        ToolSource::Agent { .. } => false,
        // Tool level, no arguments: conservative (docs/specs/2026-11-26-v2-sandbox-exec.md S16). `effective_tools` drops the tool when no
        // approval is reachable; whether a CALL is gated is `gated_with` on the call's own entry.
        ToolSource::Sandbox(_) => true,
    }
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

/// A12: the failed-code limiter of the parked fallback. Per (instance, conversation_ref, principal), in memory (single replica): after
/// `MAX_FAILURES` failed parked lookups within `WINDOW`, further codes of that key are answered with the failure text, without a lookup, for
/// `WINDOW`. Registry-path failures are never recorded. Keyed by principal so another member of a shared conversation cannot lock the owner out.
#[derive(Default)]
pub struct CodeLimiter {
    keys: std::sync::Mutex<std::collections::HashMap<(String, String, Uuid), LimiterState>>,
}

#[derive(Default)]
struct LimiterState {
    failures: Vec<std::time::Instant>,
    blocked_until: Option<std::time::Instant>,
}

impl CodeLimiter {
    pub const MAX_FAILURES: usize = 10;
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
    /// Entries beyond this many are swept of expired state before a new key is added.
    const SWEEP_AT: usize = 4096;

    /// Whether lookups of this key are currently refused.
    pub fn blocked(&self, instance: &str, conversation_ref: &str, principal: Uuid, now: std::time::Instant) -> bool {
        let mut keys = self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (instance.to_string(), conversation_ref.to_string(), principal);
        match keys.get_mut(&key) {
            Some(st) => match st.blocked_until {
                Some(until) if until > now => true,
                Some(_) => {
                    keys.remove(&key);
                    false
                }
                None => false,
            },
            None => false,
        }
    }

    /// Records one failed parked lookup; the tenth within the window starts the block.
    pub fn record_failure(&self, instance: &str, conversation_ref: &str, principal: Uuid, now: std::time::Instant) {
        let mut keys = self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if keys.len() >= Self::SWEEP_AT {
            keys.retain(|_, st| st.blocked_until.is_some_and(|u| u > now) || st.failures.iter().any(|t| now.duration_since(*t) < Self::WINDOW));
        }
        let st = keys.entry((instance.to_string(), conversation_ref.to_string(), principal)).or_default();
        st.failures.retain(|t| now.duration_since(*t) < Self::WINDOW);
        st.failures.push(now);
        if st.failures.len() >= Self::MAX_FAILURES {
            st.failures.clear();
            st.blocked_until = Some(now + Self::WINDOW);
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
        ToolSource::Builtin(_) | ToolSource::Agent { .. } => {}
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

/// What the gate reports back to a decider that asked for an acknowledgement.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Recorded {
    Resolved(ApprovalView),
    NotPending(ApprovalState),
}

/// What wakes a waiting gate. `operator` is true only for an admin deny.
#[derive(Debug)]
pub struct DecisionMsg {
    pub decision: Decision,
    pub operator: bool,
    pub surface: Surface,
    pub ack: Option<oneshot::Sender<Recorded>>,
}

/// How a decider proves it may decide approval `id` (spec 4.2).
pub enum IdCheck<'a> {
    /// A channel control: owner, slot and digest must match. Works before the entry is published.
    Channel { owner: &'a Owner, slot: &'a SlotKey, arguments_sha256: &'a str },
    /// The user API: the entry must be published and owned by `principal`, and the digest must match.
    Api { principal: PrincipalId, arguments_sha256: &'a str },
    /// An admin: any published entry.
    Admin,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecideError {
    NotFound,
    NotPending(ApprovalState),
    ArgumentsMismatch,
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
    owner: Owner,
    deadline: Instant,
    view: ApprovalView,
    canonical_args: String,
    /// O3: the `invoke` resources the call needs; `None` records nothing (not decidable by a delegate). Never serialized.
    required: Option<Vec<String>>,
    published: bool,
    tx: Option<oneshot::Sender<DecisionMsg>>,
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
    /// The same events numbered and kept for replay: what the approval event streams resume from (`admin::sse`).
    journal: crate::admin::sse::Journal<ApprovalEvent>,
    /// The activity hub that sees every event before subscribers do (docs/specs/2026-11-27-v2-activity.md E2).
    activity: Option<std::sync::Arc<crate::activity::ActivityHub>>,
}

impl Default for ApprovalRegistry {
    fn default() -> Self {
        ApprovalRegistry { inner: Mutex::default(), events: broadcast::channel(EVENT_CAPACITY).0, journal: Default::default(), activity: None }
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

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Returned by `register` when the slot already has a pending entry (a bug in the caller; it fails the call closed).
#[derive(Debug, PartialEq, Eq)]
pub struct Collision;

/// What `register` hands the gate. `expires_at` is for display only; expiry is tracked on the tokio clock, and `deadline` is
/// the instant the registry itself expires the entry at (the gate waits until exactly it).
pub struct Registered<'a> {
    pub code: String,
    pub rx: oneshot::Receiver<DecisionMsg>,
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
        owner: Owner,
        view: ApprovalView,
        canonical_args: String,
        timeout: Duration,
    ) -> Result<Registered<'_>, Collision> {
        self.register_with(key, owner, view, canonical_args, None, timeout)
    }

    /// [`Self::register`] with the call's required resources (O3).
    pub fn register_with(
        &self,
        key: &SlotKey,
        owner: Owner,
        mut view: ApprovalView,
        canonical_args: String,
        required: Option<Vec<String>>,
        timeout: Duration,
    ) -> Result<Registered<'_>, Collision> {
        let mut inner = self.lock();
        // An entry past its deadline is vacant: replace it (its sender drops, so the old receiver sees a closed channel).
        if inner.slots.get(key).is_some_and(|e| Instant::now() < e.deadline) {
            return Err(Collision);
        }
        inner.remove_slot(key);
        let code = generate_code();
        let (tx, rx) = oneshot::channel();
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
                owner,
                deadline,
                view,
                canonical_args,
                required,
                published: false,
                tx: Some(tx),
            },
        );
        Ok(Registered {
            code: code.clone(),
            rx,
            guard: Guard { registry: self, id, code },
            expires_at,
            deadline,
        })
    }

    /// The text path. No entry, expired, wrong owner and wrong code are indistinguishable (`NoMatch`) and leave a live
    /// entry untouched. Works on unpublished entries.
    pub fn decide(
        &self,
        key: &SlotKey,
        owner: &Owner,
        code: &str,
        decision: Decision,
    ) -> Result<(), NoMatch> {
        let mut inner = self.lock();
        let Some(e) = inner.slots.get(key) else {
            return Err(NoMatch);
        };
        if Instant::now() >= e.deadline {
            inner.remove_slot(key);
            return Err(NoMatch);
        }
        let code_ok = ct_eq(e.code.as_bytes(), code.to_ascii_uppercase().as_bytes());
        if e.owner != *owner || !code_ok {
            return Err(NoMatch);
        }
        // A gone receiver (the turn's wait was dropped) means the call will never run: not a success.
        let msg = DecisionMsg { decision, operator: false, surface: Surface::Channel, ack: None };
        match inner.remove_slot(key).and_then(|mut e| e.tx.take()) {
            Some(tx) => tx.send(msg).map_err(|_| NoMatch),
            None => Err(NoMatch),
        }
    }

    /// Decides approval `id` as `check` allows (spec 4.2). A `Channel` check maps every failure, expiry included, to
    /// `NotFound`; the others report an expired entry as `NotPending(Expired)`.
    pub fn decide_by_id(
        &self,
        id: Uuid,
        check: IdCheck<'_>,
        decision: Decision,
        operator: bool,
        surface: Surface,
        ack: Option<oneshot::Sender<Recorded>>,
    ) -> Result<(), DecideError> {
        let mut inner = self.lock();
        let Some(e) = inner.entry(id) else {
            return Err(DecideError::NotFound);
        };
        let expired = Instant::now() >= e.deadline;
        let digest_ok = |given: &str| ct_eq(e.view.arguments_sha256.as_bytes(), given.as_bytes());
        let channel = matches!(check, IdCheck::Channel { .. });
        let verdict = match &check {
            IdCheck::Channel { owner, slot, arguments_sha256 } => {
                let slot_ok = inner.by_id.get(&id) == Some(*slot);
                if expired || e.owner != **owner || !slot_ok || !digest_ok(arguments_sha256) {
                    Err(DecideError::NotFound)
                } else {
                    Ok(())
                }
            }
            IdCheck::Api { principal, arguments_sha256 } => {
                if !e.published || e.view.principal != *principal {
                    Err(DecideError::NotFound)
                } else if expired {
                    Err(DecideError::NotPending(ApprovalState::Expired))
                } else if !digest_ok(arguments_sha256) {
                    Err(DecideError::ArgumentsMismatch)
                } else {
                    Ok(())
                }
            }
            IdCheck::Admin => {
                if !e.published {
                    Err(DecideError::NotFound)
                } else if expired {
                    Err(DecideError::NotPending(ApprovalState::Expired))
                } else {
                    Ok(())
                }
            }
        };
        if let Err(err) = verdict {
            // An expired entry is removed whichever way it is refused; every other refusal leaves it pending.
            if expired {
                inner.remove_id(id);
            }
            return Err(err);
        }
        let msg = DecisionMsg { decision, operator, surface, ack };
        // A gone receiver means the turn was cancelled between the lookup and now.
        let sent = inner.remove_id(id).and_then(|mut e| e.tx.take()).is_some_and(|tx| tx.send(msg).is_ok());
        match sent {
            true => Ok(()),
            false if channel => Err(DecideError::NotFound),
            false => Err(DecideError::NotPending(ApprovalState::Cancelled)),
        }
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

    /// The gate's call at the deadline: true when this call removed the entry (else a decision is in flight or the entry is gone).
    pub fn take_expired(&self, id: Uuid) -> bool {
        self.lock().remove_id(id).is_some()
    }

    /// The gate's own removal on a failure path: true when it removed the entry.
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

    /// The numbered, replayable form of the events: the source of the approval event streams (ids, `Last-Event-ID`, lag handling).
    pub fn journal(&self) -> &crate::admin::sse::Journal<ApprovalEvent> {
        &self.journal
    }

    /// No subscribers is not an error.
    pub fn emit(&self, ev: ApprovalEvent) {
        if let Some(hub) = &self.activity {
            hub.approval_event(&ev);
        }
        self.journal.publish(ev.clone());
        let _ = self.events.send(ev);
    }

    pub fn pending(&self, key: &SlotKey) -> bool {
        self.lock().slots.contains_key(key)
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
        }
    }
}

impl Refusal {
    /// The refusal a decided parked request stands for (P10, P16): `denied` by an operator, `denied` by the owner, or `expired`; any
    /// other state (a cancelled request) reads as expired, the one "it was never approved" text.
    pub fn of_decided(state: &str, resolution: Option<&str>) -> Refusal {
        match (state, resolution) {
            ("denied", Some("admin")) => Refusal::OperatorDenied,
            ("denied", Some("delegate")) => Refusal::DelegateDenied,
            ("denied", _) => Refusal::Declined,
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

    /// The key of a stored request (P10): by tool when its reasons name a static gate (any reason that is not a `guard_ask`), else by
    /// tool and the stored digest. Equal to [`ApprovalKey::live`] for the call that raised the request.
    pub fn stored(tool: &str, arguments_sha256: &str, reasons: &Value) -> Self {
        let kinds = || reasons.as_array().into_iter().flatten().filter_map(|r| r["kind"].as_str());
        // A sandbox call is decided per call, however it is gated (S16): the live key of a `Sandbox` source is always the per-call one.
        let static_gate = kinds().any(|k| k != "guard_ask") && !kinds().any(|k| k == "sandbox_approval");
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
    use crate::turn::control::{Owner, SlotKey};
    use kubeclaw_store::PrincipalId;
    use std::time::Duration;


    fn view(id: u128, principal: u128) -> ApprovalView {
        ApprovalView {
            announced: false,
            decided_by: None,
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

    /// The old tuple shape; the entry belongs to the owner's principal and gets a fresh id.
    #[allow(clippy::type_complexity)]
    fn reg<'a>(
        r: &'a ApprovalRegistry,
        key: &SlotKey,
        owner: Owner,
        _tool: &str,
        timeout: Duration,
    ) -> Result<(String, oneshot::Receiver<DecisionMsg>, Guard<'a>, DateTime<Utc>), Collision> {
        let principal = owner.principal().0.as_u128();
        let id = Uuid::new_v4().as_u128();
        let g = r.register(key, owner, view(id, principal), "{}".into(), timeout)?;
        Ok((g.code, g.rx, g.guard, g.expires_at))
    }

    fn key() -> SlotKey {
        SlotKey::new("chan", "conv")
    }
    fn owner(p: u128) -> Owner {
        Owner::new(PrincipalId(uuid::Uuid::from_u128(p)), "native")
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

    #[test]
    fn the_code_limiter_blocks_after_ten_failures_for_ten_minutes_per_key() {
        let l = CodeLimiter::default();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let t0 = std::time::Instant::now();
        for i in 0..9u64 {
            l.record_failure("i", "c", a, t0 + std::time::Duration::from_secs(i));
            assert!(!l.blocked("i", "c", a, t0 + std::time::Duration::from_secs(i)), "failure {i}");
        }
        l.record_failure("i", "c", a, t0 + std::time::Duration::from_secs(9));
        assert!(l.blocked("i", "c", a, t0 + std::time::Duration::from_secs(10)));
        assert!(!l.blocked("i", "c", b, t0 + std::time::Duration::from_secs(10)), "another principal is not locked out");
        assert!(!l.blocked("i", "d", a, t0 + std::time::Duration::from_secs(10)), "another conversation");
        assert!(!l.blocked("j", "c", a, t0 + std::time::Duration::from_secs(10)), "another instance");
        assert!(l.blocked("i", "c", a, t0 + std::time::Duration::from_secs(9 + 599)));
        assert!(!l.blocked("i", "c", a, t0 + std::time::Duration::from_secs(9 + 601)), "the block ends");
        // Failures older than the window do not add up.
        for i in 0..9u64 {
            l.record_failure("i", "e", a, t0 + std::time::Duration::from_secs(i * 100));
        }
        assert!(!l.blocked("i", "e", a, t0 + std::time::Duration::from_secs(900)));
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
            let reasons = approval_reasons(&src, profile, if asked { &ask } else { &[] });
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
    async fn decide_matches_case_insensitively_and_is_single_use() {
        let r = ApprovalRegistry::new();
        let (code, rx, _g, _exp) = reg(&r, &key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            r.decide(&key(), &owner(1), &code.to_lowercase(), Decision::Approve),
            Ok(())
        );
        assert_eq!(rx.await.map(|m| m.decision), Ok(Decision::Approve));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
    }

    #[tokio::test]
    async fn decide_with_a_dropped_receiver_is_no_match_and_clears_the_entry() {
        let r = ApprovalRegistry::new();
        let (code, rx, _g, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        drop(rx);
        assert!(r.pending(&key()));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert!(!r.pending(&key()));
    }

    #[tokio::test]
    async fn wrong_owner_and_wrong_code_leave_the_entry_pending() {
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            r.decide(&key(), &owner(2), &code, Decision::Deny),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(&key(), &owner(1), "ZZZZZZ", Decision::Deny),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(
                &SlotKey::new("chan", "other"),
                &owner(1),
                &code,
                Decision::Deny
            ),
            Err(NoMatch)
        );
        assert!(r.pending(&key()));
        assert_eq!(r.decide(&key(), &owner(1), &code, Decision::Deny), Ok(()));
    }

    #[tokio::test]
    async fn anonymous_owners_are_split_by_native_identity() {
        let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = reg(&r, 
                &key(),
                Owner::new(anon, "alice"),
                "t",
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            r.decide(&key(), &Owner::new(anon, "bob"), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(&key(), &Owner::new(anon, "alice"), &code, Decision::Approve),
            Ok(())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_no_match() {
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn decide_and_take_expired_race_has_exactly_one_winner() {
        let r = ApprovalRegistry::new();
        let register = |id: u128| {
            r.register(&key(), owner(1), view(id, 1), "{}".into(), Duration::from_secs(10)).unwrap()
        };
        let sha = arguments_sha256("{}");
        let decide = |id: u128| {
            r.decide_by_id(
                Uuid::from_u128(id),
                IdCheck::Api { principal: PrincipalId(Uuid::from_u128(1)), arguments_sha256: &sha },
                Decision::Approve,
                false,
                Surface::Api,
                None,
            )
        };

        // A decision taken just before the deadline wins: the gate's `take_expired` finds the entry gone and `rx` holds it.
        let reg = register(1);
        r.publish(Uuid::from_u128(1));
        tokio::time::advance(Duration::from_secs(10) - Duration::from_millis(1)).await;
        assert_eq!(decide(1), Ok(()));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!r.take_expired(Uuid::from_u128(1)));
        let m = reg.rx.await.expect("the decision is in the receiver");
        assert_eq!(m.decision, Decision::Approve);

        // `take_expired` at the deadline wins: a later decider sees an expired approval, never a pending one.
        let reg = register(2);
        r.publish(Uuid::from_u128(2));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(r.take_expired(Uuid::from_u128(2)));
        assert_eq!(decide(2), Err(DecideError::NotFound), "the entry is gone");
        drop(reg);

        // A decider that finds the entry past its deadline removes it and reports `Expired`; the gate's receiver closes
        // without a message, which the gate treats as an expiry.
        let reg = register(3);
        r.publish(Uuid::from_u128(3));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(decide(3), Err(DecideError::NotPending(ApprovalState::Expired)));
        assert!(!r.take_expired(Uuid::from_u128(3)));
        assert!(reg.rx.await.is_err(), "rx closed without a message");
    }

    #[tokio::test]
    async fn guard_drop_removes_the_entry_and_one_entry_per_key() {
        let r = ApprovalRegistry::new();
        let (code, rx, g, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert!(reg(&r, &key(), owner(1), "t2", Duration::from_secs(60))
            .is_err());
        drop(g);
        assert!(!r.pending(&key()));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert!(rx.await.is_err(), "the removed entry's sender is dropped");
        assert!(reg(&r, &key(), owner(1), "t2", Duration::from_secs(60))
            .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_vacant_for_register() {
        let r = ApprovalRegistry::new();
        let (old, old_rx, _g, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (new, _rx, _g2, _e2) = reg(&r, &key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        assert!(
            old_rx.await.is_err(),
            "the overwritten entry's sender is dropped"
        );
        assert_eq!(
            r.decide(&key(), &owner(1), &old, Decision::Approve),
            Err(NoMatch)
        );
        assert_eq!(r.decide(&key(), &owner(1), &new, Decision::Approve), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_guard_does_not_remove_the_replacement_entry() {
        let r = ApprovalRegistry::new();
        let (_a, _arx, guard_a, _e) = reg(&r, &key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (b, _brx, _guard_b, _e2) = reg(&r, &key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        drop(guard_a);
        assert!(r.pending(&key()));
        assert_eq!(r.decide(&key(), &owner(1), &b, Decision::Approve), Ok(()));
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
        let g = r.register(&key(), owner(who), v, canon.into(), Duration::from_secs(secs)).unwrap();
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
    async fn unpublished_entries_are_invisible_to_api_admin_and_lists_but_decidable_by_channel_check() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let g = reg_id(&r, 7, 1, "{}", 60, false);
        let sha = arguments_sha256("{}");
        assert!(r.get(id).is_none());
        assert!(r.pending_for(PrincipalId(Uuid::from_u128(1))).is_empty());
        assert!(r.pending_all().is_empty());
        let api = IdCheck::Api { principal: PrincipalId(Uuid::from_u128(1)), arguments_sha256: &sha };
        assert_eq!(r.decide_by_id(id, api, Decision::Approve, false, Surface::Api, None), Err(DecideError::NotFound));
        assert_eq!(
            r.decide_by_id(id, IdCheck::Admin, Decision::Deny, true, Surface::Admin(PrincipalId(Uuid::from_u128(9))), None),
            Err(DecideError::NotFound)
        );
        let (o, k) = (owner(1), key());
        let ch = IdCheck::Channel { owner: &o, slot: &k, arguments_sha256: &sha };
        assert_eq!(r.decide_by_id(id, ch, Decision::Approve, false, Surface::Channel, None), Ok(()));
        let msg = g.rx.await.unwrap();
        assert_eq!((msg.decision, msg.operator, msg.surface), (Decision::Approve, false, Surface::Channel));
        // published: visible and listed, newest first
        let _a = reg_id(&r, 8, 1, "{}", 60, true);
        assert_eq!(r.get(Uuid::from_u128(8)).map(|(v, c)| (v.id, c)), Some((Uuid::from_u128(8), "{}".to_string())));
        assert_eq!(r.pending_for(PrincipalId(Uuid::from_u128(1))).len(), 1);
        assert_eq!(r.pending_all().len(), 1);
        assert!(r.pending_for(PrincipalId(Uuid::from_u128(2))).is_empty());
    }

    #[tokio::test]
    async fn api_check_mismatched_digest_is_arguments_mismatch_and_leaves_the_entry() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let g = reg_id(&r, 7, 1, "{}", 60, true);
        let p = PrincipalId(Uuid::from_u128(1));
        let wrong = arguments_sha256("{\"x\":1}");
        let bad = IdCheck::Api { principal: p, arguments_sha256: &wrong };
        assert_eq!(r.decide_by_id(id, bad, Decision::Approve, false, Surface::Api, None), Err(DecideError::ArgumentsMismatch));
        assert!(r.get(id).is_some(), "the entry stays pending");
        let right = arguments_sha256("{}");
        let ok = IdCheck::Api { principal: p, arguments_sha256: &right };
        assert_eq!(r.decide_by_id(id, ok, Decision::Deny, false, Surface::Api, None), Ok(()));
        let msg = g.rx.await.unwrap();
        assert_eq!((msg.decision, msg.surface), (Decision::Deny, Surface::Api));
        assert_eq!(
            r.decide_by_id(id, IdCheck::Api { principal: p, arguments_sha256: &right }, Decision::Deny, false, Surface::Api, None),
            Err(DecideError::NotFound),
            "single use"
        );
    }

    #[tokio::test]
    async fn api_check_foreign_principal_is_not_found() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let _g = reg_id(&r, 7, 1, "{}", 60, true);
        let wrong_digest = arguments_sha256("other");
        // The principal check precedes the digest check, so a foreigner learns nothing about the digest either.
        for sha in [arguments_sha256("{}"), wrong_digest] {
            let c = IdCheck::Api { principal: PrincipalId(Uuid::from_u128(2)), arguments_sha256: &sha };
            assert_eq!(r.decide_by_id(id, c, Decision::Approve, false, Surface::Api, None), Err(DecideError::NotFound));
        }
        assert!(r.get(id).is_some());
        let missing = IdCheck::Api { principal: PrincipalId(Uuid::from_u128(2)), arguments_sha256: "" };
        assert_eq!(
            r.decide_by_id(Uuid::from_u128(99), missing, Decision::Approve, false, Surface::Api, None),
            Err(DecideError::NotFound)
        );
    }

    #[tokio::test]
    async fn channel_check_requires_owner_slot_and_digest() {
        let r = ApprovalRegistry::new();
        let id = Uuid::from_u128(7);
        let _g = reg_id(&r, 7, 1, "{}", 60, false);
        let sha = arguments_sha256("{}");
        let other_sha = arguments_sha256("x");
        let (o1, o2, k, other_k) = (owner(1), owner(2), key(), SlotKey::new("chan", "elsewhere"));
        let cases = [
            IdCheck::Channel { owner: &o2, slot: &k, arguments_sha256: &sha },
            IdCheck::Channel { owner: &o1, slot: &other_k, arguments_sha256: &sha },
            IdCheck::Channel { owner: &o1, slot: &k, arguments_sha256: &other_sha },
        ];
        for c in cases {
            assert_eq!(r.decide_by_id(id, c, Decision::Approve, false, Surface::Channel, None), Err(DecideError::NotFound));
        }
        assert!(r.pending(&key()), "every mismatch leaves the entry pending");
        let ok = IdCheck::Channel { owner: &o1, slot: &k, arguments_sha256: &sha };
        assert_eq!(r.decide_by_id(id, ok, Decision::Approve, false, Surface::Channel, None), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn take_rejects_past_the_deadline() {
        let r = ApprovalRegistry::new();
        let sha = arguments_sha256("{}");
        let p = PrincipalId(Uuid::from_u128(1));
        let (o, k) = (owner(1), key());
        let _a = reg_id(&r, 7, 1, "{}", 10, true);
        tokio::time::advance(Duration::from_secs(11)).await;
        let api = IdCheck::Api { principal: p, arguments_sha256: &sha };
        assert_eq!(
            r.decide_by_id(Uuid::from_u128(7), api, Decision::Approve, false, Surface::Api, None),
            Err(DecideError::NotPending(ApprovalState::Expired))
        );
        assert!(!r.pending(&k), "the expired entry was removed");
        // by code
        let g = reg_id(&r, 8, 1, "{}", 10, true);
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(r.decide(&k, &o, &g.code, Decision::Approve), Err(NoMatch));
        // admin sees expiry as not pending; the channel check cannot tell it from a missing entry
        let g = reg_id(&r, 9, 1, "{}", 10, true);
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(
            r.decide_by_id(Uuid::from_u128(9), IdCheck::Admin, Decision::Deny, true, Surface::Admin(p), None),
            Err(DecideError::NotPending(ApprovalState::Expired))
        );
        drop(g);
        let _g = reg_id(&r, 10, 1, "{}", 10, false);
        tokio::time::advance(Duration::from_secs(11)).await;
        let ch = IdCheck::Channel { owner: &o, slot: &k, arguments_sha256: &sha };
        assert_eq!(
            r.decide_by_id(Uuid::from_u128(10), ch, Decision::Approve, false, Surface::Channel, None),
            Err(DecideError::NotFound)
        );
        assert!(!r.pending(&k));
    }

    #[tokio::test]
    async fn take_expired_after_a_decision_returns_false() {
        let r = ApprovalRegistry::new();
        let g = reg_id(&r, 7, 1, "{}", 60, true);
        assert_eq!(r.decide(&key(), &owner(1), &g.code, Decision::Approve), Ok(()));
        assert!(!r.take_expired(Uuid::from_u128(7)));
        let _g2 = reg_id(&r, 8, 1, "{}", 60, true);
        assert!(r.take_expired(Uuid::from_u128(8)));
        assert!(!r.take(Uuid::from_u128(8)));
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
        ];
        for (s, text) in resolutions {
            assert_eq!(s.as_str(), text);
            assert_eq!(Resolution::parse(text), Some(s));
            assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!(text));
        }
        assert_eq!((ApprovalState::parse("Pending"), Resolution::parse("")), (None, None));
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
        assert_eq!(approval_reasons(&src, true, &[]), serde_json::json!([{"kind": "egress_profile"}]));
        let asked = [("a", Some("why")), ("b", None)];
        assert_eq!(
            approval_reasons(&src, false, &asked),
            serde_json::json!([{"kind": "guard_ask", "guard": "a", "message": "why"}, {"kind": "guard_ask", "guard": "b"}])
        );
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
            assert_eq!(approval_reasons(&src, false, &[]), serde_json::json!([]));
            assert_eq!(
                approval_reasons(&src, false, &[("g", None)]),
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
}

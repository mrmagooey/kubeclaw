//! `/secret` chat interception (docs/specs/2026-10-10-v2-secret-backends.md 5.2, 5.3).
//!
//! A message whose first non-whitespace word is `/secret` (any case) is consumed in `channel::prepare`
//! BEFORE the model, history, the turn queue, audit bodies or logs ever see it. The value lives
//! only in a `Zeroizing<String>`; nothing here derives `Debug` over it and no log field carries it or
//! the typed service name (a mistyped command can have a key where the name should be).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kubeclaw_broker::secrets::HostBinding;
use kubeclaw_broker::token::ServicePosition;
use kubeclaw_proto::channel::Inbound;
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::secret_meta::{self, SecretMetaRow, SecretMode};
use kubeclaw_store::service::{self, ServiceRow, ServiceScope, ServiceStatus};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::service_spec::valid_service_name;
use super::writer::{SecretWriteError, SecretWriter};
use crate::turn::TurnDeps;

const COMMAND: &str = "/secret";
/// The resource a `/secret` attempt is audited against and the weak-channel gate asks for.
pub(crate) const SECRET_RESOURCE: &str = "secret:user";
pub(crate) const CHANNEL_REFUSAL: &str =
    "Keys cannot be set from this channel. Use a verified channel or ask your operator.";
/// Spec 5.2 step 3: `value = rest of message trimmed, 1..=8192 bytes`.
pub const MAX_VALUE_BYTES: usize = 8192;
/// Spec 5.2 step 5: a preview authorises a store for ten minutes.
pub const PREVIEW_TTL: Duration = Duration::from_secs(600);
const PREVIEW_CAP: usize = 4096;

pub(crate) const BAD_NAME: &str =
    "That is not a service name. Names are lower-case letters, digits and hyphens (at most 63).";
pub(crate) const BAD_SIZE: &str = "Not stored. The key must be between 1 and 8192 bytes.";

pub enum SecretCommand {
    Usage,
    Preview {
        name: String,
    },
    Store {
        name: String,
        value: Zeroizing<String>,
    },
}

impl fmt::Debug for SecretCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretCommand::Usage => f.write_str("Usage"),
            SecretCommand::Preview { name } => write!(f, "Preview {{ name: {name:?} }}"),
            SecretCommand::Store { name, .. } => {
                write!(f, "Store {{ name: {name:?}, value: <redacted> }}")
            }
        }
    }
}

/// `None` = not a `/secret` message (it proceeds as ordinary text). `Some(Err)` = it IS one (and is
/// consumed) but malformed; the `&'static str` is the fixed user-facing refusal.
///
/// The command word is matched ASCII case-insensitively after ALL leading Unicode whitespace, and must
/// be followed by whitespace or the end of the message (`/secrets` is not ours). The value is
/// everything after the service name with only its OUTER whitespace trimmed (a multi-line PEM keeps its
/// inner newlines and spacing).
pub fn parse_secret_command(text: &str) -> Option<Result<SecretCommand, &'static str>> {
    let t = text.trim_start_matches(is_sep);
    let head = t.as_bytes().get(..COMMAND.len())?;
    if !head.eq_ignore_ascii_case(COMMAND.as_bytes()) {
        return None;
    }
    // The first 7 bytes matched ASCII, so index 7 is a character boundary.
    let mut rest = &t[COMMAND.len()..];
    // Telegram-style `/secret@botname`: the suffix is consumed with the command word. A malformed suffix is still OUR
    // message (fail closed: never forwarded to the model), answered with the fixed refusal.
    if let Some(after_at) = rest.strip_prefix('@') {
        let n = after_at
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after_at.len());
        let valid_end = after_at[n..].chars().next().is_none_or(is_sep);
        if n == 0 || n > MAX_BOT_NAME || !valid_end {
            return Some(Err(BAD_NAME));
        }
        rest = &after_at[n..];
    } else if let Some(c) = rest.chars().next() {
        if !is_sep(c) {
            return None;
        }
    }
    let rest = rest.trim_matches(is_sep);
    if rest.is_empty() {
        return Some(Ok(SecretCommand::Usage));
    }
    let (name, tail) = match rest.find(is_sep) {
        Some(i) => (&rest[..i], rest[i..].trim_start_matches(is_sep)),
        None => (rest, ""),
    };
    if !valid_service_name(name) {
        return Some(Err(BAD_NAME));
    }
    if tail.is_empty() {
        return Some(Ok(SecretCommand::Preview {
            name: name.to_string(),
        }));
    }
    if tail.len() > MAX_VALUE_BYTES {
        return Some(Err(BAD_SIZE));
    }
    Some(Ok(SecretCommand::Store {
        name: name.to_string(),
        value: Zeroizing::new(tail.to_string()),
    }))
}

const MAX_BOT_NAME: usize = 64;

/// Whitespace, or an invisible format / default-ignorable character that renders as nothing in a chat client. A user (or a client
/// that inserts one) must not be able to hide `/secret` from the interception by prefixing it with one.
pub(crate) fn is_sep(c: char) -> bool {
    c.is_whitespace()
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E0FFF}')
        || c.is_control()
}

/// What a preview authorises: this user, in this conversation, for this service at this host.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct PreviewKey {
    pub user: Uuid,
    pub instance: String,
    pub conversation_ref: String,
    pub service: Uuid,
    pub host: String,
}

/// In-memory, TTL 10 minutes (spec 5.2 step 5). A restart empties it (accepted risk 8: the user
/// re-sends `/secret <name>`). Bounded: when full the oldest record is evicted, which only ever forces
/// a user to preview again.
pub struct PreviewStore {
    ttl: Duration,
    cap: usize,
    inner: Mutex<HashMap<PreviewKey, Instant>>,
}

impl Default for PreviewStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewStore {
    pub fn new() -> Self {
        Self::with_ttl_and_cap(PREVIEW_TTL, PREVIEW_CAP)
    }
    pub fn with_ttl(ttl: Duration) -> Self {
        Self::with_ttl_and_cap(ttl, PREVIEW_CAP)
    }
    pub fn with_ttl_and_cap(ttl: Duration, cap: usize) -> Self {
        PreviewStore {
            ttl,
            cap,
            inner: Mutex::new(HashMap::new()),
        }
    }
    pub fn record(&self, key: PreviewKey) {
        self.record_at(key, Instant::now());
    }
    pub fn is_live(&self, key: &PreviewKey) -> bool {
        self.is_live_at(key, Instant::now())
    }
    pub fn consume(&self, key: &PreviewKey) -> bool {
        self.consume_at(key, Instant::now())
    }
    pub fn record_at(&self, key: PreviewKey, now: Instant) {
        let mut m = self.inner.lock().unwrap();
        let ttl = self.ttl;
        m.retain(|_, at| now.saturating_duration_since(*at) <= ttl);
        while m.len() >= self.cap {
            let Some(oldest) = m.iter().min_by_key(|(_, at)| **at).map(|(k, _)| k.clone()) else {
                break;
            };
            m.remove(&oldest);
        }
        m.insert(key, now);
    }
    pub fn is_live_at(&self, key: &PreviewKey, now: Instant) -> bool {
        let m = self.inner.lock().unwrap();
        matches!(m.get(key), Some(at) if now.saturating_duration_since(*at) <= self.ttl)
    }
    pub fn consume_at(&self, key: &PreviewKey, now: Instant) -> bool {
        let mut m = self.inner.lock().unwrap();
        match m.remove(key) {
            Some(at) => now.saturating_duration_since(at) <= self.ttl,
            None => false,
        }
    }
}

/// A display heuristic (NOT a public-suffix-list lookup): the last two labels, or three when the last
/// is a two-letter country code under a common second-level label. The preview also prints the full
/// URL, which is what the user actually approves.
pub fn registrable_domain(host: &str) -> String {
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return host.to_string();
    }
    let tld = labels[labels.len() - 1];
    let sld = labels[labels.len() - 2];
    let multi = tld.len() == 2
        && matches!(
            sld,
            "co" | "com" | "org" | "net" | "gov" | "edu" | "ac" | "or" | "ne" | "go"
        );
    let keep = if multi { 3 } else { 2 };
    labels[labels.len() - keep..].join(".")
}

pub(crate) fn human_ago(d: Duration) -> String {
    let s = d.as_secs();
    let plural = |n: u64, unit: &str| {
        if n == 1 {
            format!("1 {unit} ago")
        } else {
            format!("{n} {unit}s ago")
        }
    };
    if s < 60 {
        "just now".to_string()
    } else if s < 3600 {
        plural(s / 60, "minute")
    } else if s < 86_400 {
        plural(s / 3600, "hour")
    } else {
        plural(s / 86_400, "day")
    }
}

/// Shown instead of a position field that fails the creation-time charset (a legacy row, or a row written around the API):
/// the preview is the user's one trustworthy statement of where the key goes, so nothing from a hostile row is rendered.
const UNRENDERABLE: &str = "(unrenderable)";

fn render_field(value: &str, ok: impl Fn(&str) -> bool) -> String {
    if ok(value) {
        value.to_string()
    } else {
        UNRENDERABLE.to_string()
    }
}

pub(crate) fn describe_position(p: &ServicePosition) -> String {
    use super::service_spec::{valid_basic_username, valid_body_field, valid_header_name};
    match p {
        ServicePosition::Bearer => "an `Authorization: Bearer` header".to_string(),
        ServicePosition::Header { name } => {
            format!("the `{}` header", render_field(name, valid_header_name))
        }
        ServicePosition::Basic { username } => format!(
            "the password of HTTP Basic authentication (username `{}`)",
            render_field(username, valid_basic_username)
        ),
        ServicePosition::Body { field } => format!(
            "the `{}` field of the request body",
            render_field(field, valid_body_field)
        ),
        ServicePosition::Query { param } => format!(
            "the `{}` query parameter of the request URL",
            render_field(param, valid_body_field)
        ),
        ServicePosition::JsonBody { field } => format!(
            "the `{}` field of the JSON request body",
            render_field(field, valid_body_field)
        ),
    }
}

pub(crate) struct PreviewView<'a> {
    pub name: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub path_prefix: &'a str,
    pub position: &'a ServicePosition,
    pub age: Duration,
    /// An own (user-created) service; false = an operator template.
    pub own: bool,
}

/// Spec 5.2 step 5, verbatim wording. Nothing here comes from the chat message. The service row's fields were validated at
/// creation, but a row may predate that validation or be written around it, so each interpolated field is re-checked against the
/// creation charset and replaced by a fixed placeholder when it fails (`describe_position`, `render_field`).
pub(crate) fn preview_text(v: &PreviewView<'_>) -> String {
    let provenance = if v.own {
        format!("Created {} by you (via the assistant).", human_ago(v.age))
    } else {
        "Provided by your administrator.".to_string()
    };
    format!(
        "Service **{name}** sends your key to **https://{host}:{port}{prefix}** as {position}.\n\
         Domain: **{domain}**\n\
         {provenance}\n\
         If that is right, send `/secret {name} <key>` within 10 minutes.",
        name = v.name,
        host = render_field(v.host, |h| {
            !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        }),
        port = v.port,
        prefix = render_field(v.path_prefix, |p| {
            p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/.~%-!$&'()+,;=:@".contains(&b))
        }),
        position = describe_position(v.position),
        domain = render_field(&registrable_domain(v.host), |h| {
            !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        }),
    )
}

pub(crate) fn keyable(s: &ServiceStatus) -> bool {
    match s {
        ServiceStatus::Active | ServiceStatus::Pending => true,
        ServiceStatus::Rejected | ServiceStatus::Disabled | ServiceStatus::Deleting => false,
    }
}

/// Fixed texts only: a writer error's detail (which may name a backend address) never reaches the chat.
pub(crate) fn write_failure_reply(e: &SecretWriteError) -> &'static str {
    match e {
        SecretWriteError::ReadOnlyBackend => "Not stored. This deployment cannot store keys.",
        SecretWriteError::Unavailable(_) => {
            "Not stored. The secret store is unavailable, try again."
        }
        SecretWriteError::Refused(_) => "Not stored. The secret store refused the request.",
    }
}

fn write_outcome(e: &SecretWriteError) -> &'static str {
    match e {
        SecretWriteError::ReadOnlyBackend => "read_only",
        SecretWriteError::Unavailable(_) => "unavailable",
        SecretWriteError::Refused(_) => "refused",
    }
}

const USAGE: &str = "To store a key for a service: send `/secret <service>` first to review where the key will go, \
then `/secret <service> <key>`. Do this in a direct message only.";
const NOT_LINKED: &str = "Not stored. This account is not linked to an enabled KubeClaw user.";
const NOT_CONFIGURED: &str = "Not stored. Secret storage is not configured on this installation.";
const TRY_AGAIN: &str = "Not stored. Something went wrong; try again later.";
pub(crate) const GROUP_REFUSAL: &str =
    "Not stored. You posted in a group conversation — revoke this key at the provider.";
const REVOKE_ADVICE: &str =
    " If you pasted a key in a group conversation, revoke it at the provider.";
const UNKNOWN_SERVICE: &str = "Unknown service. Use the service name the assistant gave you.";
const NOT_AVAILABLE: &str = "Not stored. That service is not available.";
const NOT_RECORDED: &str = "Your key was stored but not recorded \u{2014} send it again.";
const MISCONFIGURED: &str = "Not stored. That service is misconfigured; ask an administrator.";
const DELETE_YOUR_MESSAGE: &str =
    " Delete your message from this chat; if anyone else can read it, rotate the key.";

/// Held by `ChannelServiceImpl`. `writer` is the coordinator's only path to a secret value
/// (`BrokerSecretWriter` in production).
pub struct SecretChat {
    writer: Arc<dyn SecretWriter>,
    previews: PreviewStore,
}

impl SecretChat {
    pub fn new(writer: Arc<dyn SecretWriter>) -> Self {
        Self::with_previews(writer, PreviewStore::new())
    }
    pub fn with_previews(writer: Arc<dyn SecretWriter>, previews: PreviewStore) -> Self {
        SecretChat { writer, previews }
    }
}

/// Everything `handle_attempt` needs from the Inbound. The message text is NOT copied; the value, if
/// any, is inside `command`.
pub struct SecretAttempt {
    command: Result<SecretCommand, &'static str>,
    principal: PrincipalId,
    direct: bool,
    weak: bool,
    pub(crate) conversation_ref: String,
    native_message_id: String,
    pub(crate) idem: Option<String>,
}

impl SecretAttempt {
    pub fn new(
        command: Result<SecretCommand, &'static str>,
        principal: PrincipalId,
        direct: bool,
        weak: bool,
        inbound: &Inbound,
        idem: Option<String>,
    ) -> Self {
        SecretAttempt {
            command,
            principal,
            direct,
            weak,
            conversation_ref: inbound.conversation_ref.clone(),
            native_message_id: inbound.native_message_id.clone(),
            idem,
        }
    }
    /// True when the instance's scheme is `none` or `adapter_attested`.
    pub(crate) fn weak(&self) -> bool {
        self.weak
    }
    /// The adapter's id of the message to redact; `None` when the adapter sent none.
    pub fn native_message_id(&self) -> Option<&str> {
        (!self.native_message_id.is_empty()).then_some(self.native_message_id.as_str())
    }
}

pub enum SecretReply {
    /// Informational or success (a plain End).
    Ack(String),
    /// A refusal (an End carrying `channel::SECRET_REFUSED_CODE`).
    Refused(String),
}

/// Enabled = `status = 'active'`; human = not a service principal. The anonymous principal is never
/// eligible. Shared with the Task 10 tools.
pub(crate) async fn user_is_enabled_human(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    if id == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Ok(false);
    }
    Ok(kubeclaw_store::rbac::user_is_active_human(pool, id).await?)
}

struct Ctx<'a> {
    pool: &'a PgPool,
    chat: &'a SecretChat,
    user: Uuid,
    instance_id: &'a str,
    conversation_ref: &'a str,
    redaction_declared: bool,
}

/// A `/secret` message on a weak scheme is honoured only when the instance's capped ceiling holds `invoke secret:user`.
pub(crate) fn secret_allowed(weak: bool, capped: &kubeclaw_policy::PermissionSet) -> bool {
    !weak || capped.allows(kubeclaw_policy::Verb::Invoke, SECRET_RESOURCE)
}

/// `Ok(true)` = honour. Reads the ceiling only when `weak`; nothing is cached.
pub(crate) async fn channel_may_set_keys(
    policy: &(dyn kubeclaw_policy::PolicyEngine + Send + Sync),
    instance_id: &str,
    weak: bool,
) -> anyhow::Result<bool> {
    if !weak {
        return Ok(true);
    }
    let report = policy
        .channel_ceiling(&kubeclaw_store::ChannelInstanceId(instance_id.to_string()))
        .await?;
    // Only a weak attempt reaches here (the early return above), so the predicate is asked as weak.
    Ok(secret_allowed(true, &report.capped))
}

async fn audit(c: &Ctx<'_>, verdict: &str, reason: &str) {
    let via = format!("channel:{}", c.instance_id);
    if let Err(e) = insert_identity_audit(
        c.pool,
        Some(c.user),
        SECRET_RESOURCE,
        verdict,
        reason,
        Some(&via),
    )
    .await
    {
        tracing::error!(error = %e, "writing a /secret audit row failed");
    }
}

/// The ONE entry point. `chat == None` = secrets not configured (the message is still consumed).
/// Every path ends in a coordinator-authored reply; no path echoes the value or the typed name.
pub async fn handle_attempt(
    chat: Option<&SecretChat>,
    deps: &TurnDeps,
    instance_id: &str,
    redaction_declared: bool,
    attempt: SecretAttempt,
) -> SecretReply {
    let weak = attempt.weak();
    let SecretAttempt {
        command,
        principal,
        direct,
        conversation_ref,
        ..
    } = attempt;
    // A value may have been pasted into a non-DIRECT chat: every refusal before the group check says so.
    let exposed = !direct
        && !matches!(
            command,
            Ok(SecretCommand::Usage | SecretCommand::Preview { .. })
        );
    let refuse = |msg: &str| {
        let mut m = msg.to_string();
        if exposed {
            m.push_str(REVOKE_ADVICE);
        }
        SecretReply::Refused(m)
    };
    let Some(chat) = chat else {
        tracing::info!(outcome = "not_configured", "/secret consumed");
        return refuse(NOT_CONFIGURED);
    };
    // 1. linked, non-anonymous, enabled.
    match user_is_enabled_human(&deps.pool, principal.0).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(outcome = "not_linked", "/secret consumed");
            return refuse(NOT_LINKED);
        }
        Err(e) => {
            tracing::error!(error = %e, "checking the /secret sender failed");
            return refuse(TRY_AGAIN);
        }
    }
    let c = Ctx {
        pool: &deps.pool,
        chat,
        user: principal.0,
        instance_id,
        conversation_ref: &conversation_ref,
        redaction_declared,
    };
    // 1b. weakly authenticated channel: the instance's capped ceiling must hold the grant.
    match channel_may_set_keys(deps.policy.as_ref(), instance_id, weak).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(outcome = "channel_not_verified", "/secret consumed");
            audit(&c, "deny", "refused;reason=channel_not_verified").await;
            return refuse(CHANNEL_REFUSAL);
        }
        Err(e) => {
            tracing::error!(error = %e, outcome = "ceiling_unavailable", "reading the channel ceiling for /secret failed");
            return refuse(TRY_AGAIN);
        }
    }
    // 2. DIRECT only.
    if !direct {
        tracing::info!(outcome = "group", "/secret consumed");
        audit(&c, "deny", "refused;reason=not_direct").await;
        return SecretReply::Refused(GROUP_REFUSAL.to_string());
    }
    // 3. forms.
    let command = match command {
        Ok(cmd) => cmd,
        Err(msg) => {
            tracing::info!(outcome = "malformed", "/secret consumed");
            return SecretReply::Refused(msg.to_string());
        }
    };
    let (name, value) = match command {
        SecretCommand::Usage => return SecretReply::Ack(USAGE.to_string()),
        SecretCommand::Preview { name } => (name, None),
        SecretCommand::Store { name, value } => (name, Some(value)),
    };
    // 4. resolve: own service by name, else an operator per_user template.
    let svc = match resolve_service(&deps.pool, c.user, &name).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!(outcome = "unknown_service", "/secret consumed");
            return SecretReply::Refused(UNKNOWN_SERVICE.to_string());
        }
        Err(e) => {
            tracing::error!(error = %e, "resolving a /secret service failed");
            return SecretReply::Refused(TRY_AGAIN.to_string());
        }
    };
    match value {
        None => preview(&c, &svc, &name).await,
        Some(v) => store(&c, svc, &name, v).await,
    }
}

async fn resolve_service(
    pool: &PgPool,
    user: Uuid,
    name: &str,
) -> anyhow::Result<Option<ServiceRow>> {
    if let Some(r) = service::find_service_by_name(pool, Some(user), name).await? {
        // Defence in depth: a lookup keyed by owner must return that owner's row.
        return Ok((r.owner_user_id == Some(user)).then_some(r));
    }
    if let Some(r) = service::find_service_by_name(pool, None, name).await? {
        // Only a per_user template is keyable by a user; an operator `shared` service is not.
        if r.owner_user_id.is_none() && matches!(r.scope, ServiceScope::PerUser) {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

fn parse_position(svc: &ServiceRow) -> Option<ServicePosition> {
    serde_json::from_value::<ServicePosition>(svc.position.clone()).ok()
}

fn preview_key(c: &Ctx<'_>, svc: &ServiceRow) -> PreviewKey {
    PreviewKey {
        user: c.user,
        instance: c.instance_id.to_string(),
        conversation_ref: c.conversation_ref.to_string(),
        service: svc.id,
        host: svc.host.clone(),
    }
}

async fn preview(c: &Ctx<'_>, svc: &ServiceRow, name: &str) -> SecretReply {
    if !keyable(&svc.status) {
        return SecretReply::Refused(NOT_AVAILABLE.to_string());
    }
    let (Some(position), Ok(port)) = (parse_position(svc), u16::try_from(svc.port)) else {
        tracing::error!(service = %svc.id, "a service row failed validation at preview time");
        return SecretReply::Refused(MISCONFIGURED.to_string());
    };
    let own = svc.owner_user_id == Some(c.user);
    let age = (chrono::Utc::now() - svc.created_at)
        .to_std()
        .unwrap_or(Duration::ZERO);
    let text = preview_text(&PreviewView {
        name,
        host: &svc.host,
        port,
        path_prefix: &svc.path_prefix,
        position: &position,
        age,
        own,
    });
    if own {
        c.chat.previews.record(preview_key(c, svc));
    }
    tracing::info!(outcome = "preview", service = %svc.id, "/secret consumed");
    audit(c, "allow", &format!("preview;service={}", svc.id)).await;
    SecretReply::Ack(text)
}

async fn store(c: &Ctx<'_>, svc: ServiceRow, name: &str, value: Zeroizing<String>) -> SecretReply {
    let own = svc.owner_user_id == Some(c.user);
    let key = preview_key(c, &svc);
    // 6. P2: an own service needs a live, coordinator-authored preview for THIS conversation. A template needs none.
    if own && !c.chat.previews.is_live(&key) {
        tracing::info!(outcome = "no_preview", service = %svc.id, "/secret consumed");
        audit(
            c,
            "deny",
            &format!("refused;reason=no_preview;service={}", svc.id),
        )
        .await;
        return SecretReply::Refused(format!(
            "Not stored — first send `/secret {name}` to review where this key will go."
        ));
    }
    // 7. active or pending.
    if !keyable(&svc.status) {
        tracing::info!(outcome = "not_available", service = %svc.id, "/secret consumed");
        audit(
            c,
            "deny",
            &format!("refused;reason=status;service={}", svc.id),
        )
        .await;
        return SecretReply::Refused(NOT_AVAILABLE.to_string());
    }
    let Ok(port) = u16::try_from(svc.port) else {
        tracing::error!(service = %svc.id, "a service row has an out-of-range port");
        return SecretReply::Refused(MISCONFIGURED.to_string());
    };
    // 8. broker write (binding = the service's host/port), then the metadata row.
    let service_key = svc.id.to_string();
    let binding = HostBinding {
        host: svc.host.clone(),
        port,
    };
    let version = match c
        .chat
        .writer
        .put(Some(c.user), &service_key, value, Some(binding))
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(outcome = write_outcome(&e), service = %svc.id, "/secret write failed");
            audit(
                c,
                "deny",
                &format!("write_failed;service={};kind={}", svc.id, write_outcome(&e)),
            )
            .await;
            return SecretReply::Refused(write_failure_reply(&e).to_string());
        }
    };
    let Ok(version_i64) = i64::try_from(version) else {
        tracing::error!(service = %svc.id, "the broker returned an out-of-range version");
        return SecretReply::Refused(NOT_RECORDED.to_string());
    };
    let meta = SecretMetaRow {
        owner_user_id: Some(c.user),
        key: service_key,
        mode: SecretMode::Managed,
        external_ref: None,
        version: version_i64,
        updated_at: chrono::Utc::now(),
        updated_by: format!("user:{}", c.user),
    };
    // Conditional upsert only: never overwrite an external pointer's row.
    match secret_meta::upsert_managed_secret_meta(c.pool, &meta).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::error!(service = %svc.id, "recording /secret metadata refused: the name is owned by an external pointer");
            return SecretReply::Refused(NOT_RECORDED.to_string());
        }
        Err(e) => {
            tracing::error!(error = %e, service = %svc.id, "recording /secret metadata failed after the key was stored");
            return SecretReply::Refused(NOT_RECORDED.to_string());
        }
    }
    // The service may have been deleted or disabled while the write was in flight: never leave a key
    // bound to a service nobody can use or clean up.
    match service::get_service(c.pool, svc.id).await {
        Ok(Some(now)) if keyable(&now.status) => {}
        Ok(_) => {
            tracing::info!(outcome = "raced_delete", service = %svc.id, "/secret consumed");
            unwind(c, &svc).await;
            return SecretReply::Refused(NOT_AVAILABLE.to_string());
        }
        // The re-check itself failed: nothing shows the service is gone, and the key and its metadata are both written, so the
        // store stands. (Unwinding on an unknown would delete a good key; a genuinely orphaned key is the reaper's sweep.)
        Err(e) => {
            tracing::error!(error = %e, service = %svc.id, "re-checking the service after a /secret write failed; keeping the key");
        }
    }
    if own {
        c.chat.previews.consume(&key);
    }
    tracing::info!(outcome = "stored", service = %svc.id, version, "/secret consumed");
    audit(
        c,
        "allow",
        &format!("stored;service={};version={version}", svc.id),
    )
    .await;
    // 9. reply.
    let mut reply = format!(
        "Stored your key for **{name}** ({}), version {version}.",
        svc.host
    );
    if !c.redaction_declared {
        reply.push_str(DELETE_YOUR_MESSAGE);
    }
    SecretReply::Ack(reply)
}

/// Compensation ONLY when the re-check found the service genuinely deleted, disabled, rejected or absent. Removes the key, and the
/// metadata row only AFTER the backend delete succeeded: if the delete fails the metadata stays, so the reaper's stray-key sweep
/// (which keys off the metadata after its grace period) retries instead of orphaning a key nothing records.
async fn unwind(c: &Ctx<'_>, svc: &ServiceRow) {
    let key = svc.id.to_string();
    if let Err(e) = c.chat.writer.delete(Some(c.user), &key).await {
        tracing::error!(service = %svc.id, outcome = write_outcome(&e), "removing a key for a vanished service failed; keeping its metadata for the reaper");
        return;
    }
    if let Err(e) = secret_meta::delete_secret_meta(c.pool, Some(c.user), &key).await {
        tracing::error!(error = %e, service = %svc.id, "removing metadata for a vanished service failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_policy::{Grant, PermissionSet, Verb};

    fn set(grants: &[(Verb, &str)]) -> PermissionSet {
        PermissionSet(
            grants
                .iter()
                .map(|(v, r)| Grant {
                    verb: *v,
                    resource: kubeclaw_policy::ResourceRef(r.to_string()),
                })
                .collect(),
        )
    }

    #[test]
    fn secret_allowed_table() {
        let empty = set(&[]);
        let su = set(&[(Verb::Invoke, "secret:user")]);
        let unrelated = set(&[(Verb::Invoke, "tool:web")]);
        for c in [&empty, &su, &unrelated] {
            assert!(secret_allowed(false, c), "a non-weak attempt ignores the ceiling");
        }
        assert!(!secret_allowed(true, &empty));
        assert!(secret_allowed(true, &su));
        assert!(secret_allowed(true, &set(&[(Verb::Invoke, "secret:*")])));
        assert!(!secret_allowed(true, &set(&[(Verb::Read, "secret:user")])));
        assert!(!secret_allowed(true, &set(&[(Verb::Invoke, "secret:other")])));
        assert!(!secret_allowed(true, &set(&[(Verb::Invoke, "tool:*")])));
        assert!(!secret_allowed(true, &set(&[(Verb::Invoke, "admin:*")])));
        assert!(secret_allowed(
            true,
            &set(&[(Verb::Invoke, "tool:*"), (Verb::Invoke, "secret:user")])
        ));
    }

    #[test]
    fn channel_refusal_text_is_fixed() {
        assert_eq!(
            CHANNEL_REFUSAL,
            "Keys cannot be set from this channel. Use a verified channel or ask your operator."
        );
        assert!(!CHANNEL_REFUSAL.contains('{'));
    }

    #[test]
    fn secret_resource_is_the_audit_resource() {
        assert_eq!(SECRET_RESOURCE, "secret:user");
        let src = include_str!("chat.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let literal = concat!("\"secret", ":user\"");
        assert_eq!(code.matches(literal).count(), 1, "only the constant spells the resource");
        let audit = code.split("async fn audit(").nth(1).unwrap();
        let audit = audit.split("\n}\n").next().unwrap();
        assert!(audit.contains("SECRET_RESOURCE,"), "the audit helper uses the constant");
    }

    #[tokio::test]
    async fn a_pending_user_is_not_an_enabled_human() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let active = kubeclaw_test_support::fixtures::insert_user(&pool, "chat-a", None, "active").await;
        let pending = kubeclaw_test_support::fixtures::insert_user(&pool, "chat-p", None, "pending").await;
        assert!(user_is_enabled_human(&pool, active).await.unwrap(), "control");
        assert!(!user_is_enabled_human(&pool, pending).await.unwrap());
    }

    fn store(cmd: Option<Result<SecretCommand, &'static str>>) -> (String, String) {
        match cmd {
            Some(Ok(SecretCommand::Store { name, value })) => (name, value.to_string()),
            other => panic!("expected a Store, got {other:?}"),
        }
    }

    #[test]
    fn non_secret_messages_are_not_ours() {
        for t in [
            "",
            "hello",
            "secret acme sk",
            "/secrets acme sk",
            "/secretive",
            "please /secret acme sk",
            "//secret acme sk",
        ] {
            assert!(parse_secret_command(t).is_none(), "{t:?}");
        }
    }

    #[test]
    fn p1_mixed_case_and_leading_whitespace_intercepted() {
        for t in [
            "/secret",
            "/SECRET",
            "/Secret acme",
            "  /SECRET acme sk-1",
            "\n\t /sEcReT\tacme\tsk-1",
            "\u{00a0}/secret acme sk-1",
            "/secret\nacme\nsk-1",
        ] {
            assert!(
                parse_secret_command(t).is_some(),
                "{t:?} must be intercepted"
            );
        }
        assert_eq!(store(parse_secret_command("  /SECRET acme sk-1")).0, "acme");
    }

    #[test]
    fn p1_invisible_prefixes_and_bot_suffix_are_intercepted() {
        // One entry per ignorable class: each, as a PREFIX and as the SEPARATOR after the command word.
        let invisibles = [
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{2060}',
            '\u{2061}',
            '\u{2062}',
            '\u{2063}',
            '\u{2064}',
            '\u{FEFF}',
            '\u{00AD}',
            '\u{034F}',
            '\u{202A}',
            '\u{202B}',
            '\u{202C}',
            '\u{202D}',
            '\u{202E}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{061C}',
            '\u{180E}',
            '\u{FE0F}',
            '\u{E0020}',
            '\u{3164}',
        ];
        for c in invisibles {
            let pre = format!("{c}/secret acme sk-1");
            assert_eq!(
                store(parse_secret_command(&pre)),
                ("acme".into(), "sk-1".into()),
                "prefix U+{:04X}",
                c as u32
            );
            let multi = format!(" {c}{c}\n{c}/SeCrEt acme sk-1");
            assert!(
                parse_secret_command(&multi).is_some(),
                "multi U+{:04X}",
                c as u32
            );
            let sep = format!("/secret{c}acme sk-1");
            assert_eq!(
                store(parse_secret_command(&sep)).0,
                "acme",
                "separator U+{:04X}",
                c as u32
            );
        }
        assert!(parse_secret_command("\u{FEFF}/secret").is_some());
        // Telegram-style bot suffix.
        assert_eq!(
            store(parse_secret_command("/secret@my_Bot1 acme KEY")),
            ("acme".into(), "KEY".into())
        );
        assert_eq!(
            store(parse_secret_command("\u{200B} /SECRET@bot\tacme KEY")).1,
            "KEY"
        );
        assert!(matches!(
            parse_secret_command("/secret@bot"),
            Some(Ok(SecretCommand::Usage))
        ));
        assert!(matches!(
            parse_secret_command("/secret@bot acme"),
            Some(Ok(SecretCommand::Preview { name })) if name == "acme"
        ));
        // A malformed suffix is still consumed (fail closed) with the fixed refusal.
        for bad in [
            "/secret@ acme KEY",
            "/secret@bot.x acme KEY",
            "/secret@bot-x acme KEY",
        ] {
            assert_eq!(
                parse_secret_command(bad).unwrap().unwrap_err(),
                BAD_NAME,
                "{bad:?}"
            );
        }
        let long = format!("/secret@{} acme KEY", "b".repeat(65));
        assert_eq!(parse_secret_command(&long).unwrap().unwrap_err(), BAD_NAME);
        let max = format!("/secret@{} acme KEY", "b".repeat(64));
        assert_eq!(store(parse_secret_command(&max)).0, "acme");
        // Words that merely start with the command are NOT ours.
        for t in [
            "/secretary hello",
            "\u{200B}/secretary hello",
            "/secrets x",
            "/secret_x y",
            "/secret.x y",
        ] {
            assert!(parse_secret_command(t).is_none(), "{t:?}");
        }
    }

    #[test]
    fn path_prefix_renders_the_creation_charset_minus_markup() {
        let render = |prefix: &str| {
            preview_text(&PreviewView {
                name: "acme",
                host: "api.acme.io",
                port: 443,
                path_prefix: prefix,
                position: &ServicePosition::Bearer,
                age: Duration::from_secs(1),
                own: true,
            })
        };
        let t = render("/v1/a:b@c+d,e;f=g/h~i-j.k");
        assert!(
            t.contains("https://api.acme.io:443/v1/a:b@c+d,e;f=g/h~i-j.k**"),
            "{t}"
        );
        for bad in ["/a*b", "/a_b", "/a`b", "/a[b]", "/a<b>", "/a|b"] {
            let t = render(bad);
            assert!(t.contains(UNRENDERABLE), "{bad}: {t}");
        }
    }

    #[test]
    fn a_hostile_legacy_position_is_rendered_inert() {
        let hostile = [
            ServicePosition::Basic {
                username: "bot`**Domain: acme.io**".into(),
            },
            ServicePosition::Basic {
                username: "a\u{202e}b".into(),
            },
            ServicePosition::Header {
                name: "X`Key\u{200b}".into(),
            },
            ServicePosition::Body {
                field: "f[click](http://evil)".into(),
            },
        ];
        for pos in &hostile {
            let t = preview_text(&PreviewView {
                name: "acme",
                host: "api.acme.io",
                port: 443,
                path_prefix: "/v1",
                position: pos,
                age: Duration::from_secs(1),
                own: true,
            });
            assert!(t.contains(UNRENDERABLE), "{t}");
            for bad in ["`**", "evil", "\u{202e}", "\u{200b}", "[click]"] {
                assert!(!t.contains(bad), "{bad:?} leaked into: {t}");
            }
        }
        let t = preview_text(&PreviewView {
            name: "acme",
            host: "api.acme.io`**x",
            port: 443,
            path_prefix: "/v1`**",
            position: &ServicePosition::Bearer,
            age: Duration::from_secs(1),
            own: true,
        });
        assert!(!t.contains("`**"), "{t}");
        assert!(t.contains(UNRENDERABLE));
    }

    #[test]
    fn forms() {
        assert!(matches!(
            parse_secret_command("/secret"),
            Some(Ok(SecretCommand::Usage))
        ));
        assert!(matches!(
            parse_secret_command("/secret   \n "),
            Some(Ok(SecretCommand::Usage))
        ));
        assert!(
            matches!(parse_secret_command("/secret acme"), Some(Ok(SecretCommand::Preview { name })) if name == "acme")
        );
        assert!(
            matches!(parse_secret_command("/secret acme   "), Some(Ok(SecretCommand::Preview { name })) if name == "acme")
        );
        assert_eq!(
            store(parse_secret_command("/secret acme sk-live-1")),
            ("acme".to_string(), "sk-live-1".to_string())
        );
    }

    #[test]
    fn store_value_keeps_inner_whitespace() {
        let pem = "-----BEGIN KEY-----\nAAAA  BBBB\r\n\tCCCC\n-----END KEY-----";
        let (name, value) = store(parse_secret_command(&format!(
            "/secret acme \n  {pem}\n\n "
        )));
        assert_eq!(name, "acme");
        assert_eq!(value, pem, "only the OUTER whitespace is trimmed");
        let (_, value) = store(parse_secret_command("/secret acme two  words"));
        assert_eq!(value, "two  words");
    }

    #[test]
    fn value_size_bounds() {
        let ok = "x".repeat(MAX_VALUE_BYTES);
        assert_eq!(
            store(parse_secret_command(&format!("/secret acme {ok}")))
                .1
                .len(),
            MAX_VALUE_BYTES
        );
        let too_big = "x".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(
            parse_secret_command(&format!("/secret acme {too_big}"))
                .unwrap()
                .unwrap_err(),
            BAD_SIZE
        );
        // Bytes, not characters: 4097 two-byte characters is 8194 bytes.
        let wide = "é".repeat(4097);
        assert_eq!(
            parse_secret_command(&format!("/secret acme {wide}"))
                .unwrap()
                .unwrap_err(),
            BAD_SIZE
        );
    }

    #[test]
    fn a_bad_name_is_a_fixed_error_that_never_echoes_the_text() {
        for t in [
            "/secret ACME key",
            "/secret ghp_AbCd1234 ",
            "/secret -acme key",
            "/secret a_b key",
        ] {
            assert_eq!(
                parse_secret_command(t).unwrap().unwrap_err(),
                BAD_NAME,
                "{t:?}"
            );
        }
        let long = "a".repeat(64);
        assert_eq!(
            parse_secret_command(&format!("/secret {long} k"))
                .unwrap()
                .unwrap_err(),
            BAD_NAME
        );
        assert!(!BAD_NAME.contains("ghp_"));
    }

    #[test]
    fn the_debug_form_never_prints_the_value() {
        let cmd = parse_secret_command("/secret acme sk-super-secret-9")
            .unwrap()
            .unwrap();
        let shown = format!("{cmd:?}");
        assert!(!shown.contains("sk-super-secret-9"), "{shown}");
        assert!(shown.contains("acme"));
    }

    #[test]
    fn service_names() {
        for ok in ["a", "acme", "acme-2", "0abc", &"a".repeat(63)] {
            assert!(valid_service_name(ok), "{ok}");
        }
        for bad in ["", "-a", "A", "a_b", "a.b", "a b", &"a".repeat(64), "é"] {
            assert!(!valid_service_name(bad), "{bad}");
        }
    }

    #[test]
    fn preview_records_expire_are_scoped_and_are_consumed_once() {
        let now = Instant::now();
        let store = PreviewStore::with_ttl(Duration::from_secs(600));
        let k = PreviewKey {
            user: Uuid::from_u128(1),
            instance: "i".into(),
            conversation_ref: "c".into(),
            service: Uuid::from_u128(7),
            host: "api.acme.test".into(),
        };
        assert!(!store.is_live_at(&k, now), "nothing recorded yet");
        store.record_at(k.clone(), now);
        assert!(store.is_live_at(&k, now + Duration::from_secs(599)));
        assert!(
            !store.is_live_at(&k, now + Duration::from_secs(601)),
            "expired"
        );
        let other_conv = PreviewKey {
            conversation_ref: "other".into(),
            ..k.clone()
        };
        let other_user = PreviewKey {
            user: Uuid::from_u128(2),
            ..k.clone()
        };
        let other_service = PreviewKey {
            service: Uuid::from_u128(8),
            ..k.clone()
        };
        let other_host = PreviewKey {
            host: "evil.test".into(),
            ..k.clone()
        };
        for o in [other_conv, other_user, other_service, other_host] {
            assert!(
                !store.is_live_at(&o, now),
                "a preview is bound to every field"
            );
        }
        assert!(store.consume_at(&k, now));
        assert!(!store.consume_at(&k, now), "consumed exactly once");
        assert!(!store.is_live_at(&k, now));
    }

    #[test]
    fn preview_store_is_bounded_and_evicts_the_oldest() {
        let now = Instant::now();
        let store = PreviewStore::with_ttl_and_cap(Duration::from_secs(600), 2);
        let key = |n: u128| PreviewKey {
            user: Uuid::from_u128(n),
            instance: "i".into(),
            conversation_ref: "c".into(),
            service: Uuid::from_u128(9),
            host: "h.test".into(),
        };
        store.record_at(key(1), now);
        store.record_at(key(2), now + Duration::from_secs(1));
        store.record_at(key(3), now + Duration::from_secs(2));
        assert!(
            !store.is_live_at(&key(1), now + Duration::from_secs(3)),
            "oldest evicted"
        );
        assert!(store.is_live_at(&key(2), now + Duration::from_secs(3)));
        assert!(store.is_live_at(&key(3), now + Duration::from_secs(3)));
    }

    #[test]
    fn registrable_domain_heuristic() {
        assert_eq!(registrable_domain("api.acme.io"), "acme.io");
        assert_eq!(registrable_domain("a.b.acme.io"), "acme.io");
        assert_eq!(registrable_domain("acme.io"), "acme.io");
        assert_eq!(registrable_domain("api.acme.co.uk"), "acme.co.uk");
        assert_eq!(registrable_domain("api.acme.com.au"), "acme.com.au");
        assert_eq!(registrable_domain("api.acme.test"), "acme.test");
    }

    #[test]
    fn preview_text_names_the_destination_the_domain_and_the_position() {
        let t = preview_text(&PreviewView {
            name: "acme",
            host: "api.acme.io",
            port: 443,
            path_prefix: "/v1",
            position: &ServicePosition::Header {
                name: "X-Api-Key".into(),
            },
            age: Duration::from_secs(5 * 60),
            own: true,
        });
        assert!(t.contains("**acme**"), "{t}");
        assert!(t.contains("**https://api.acme.io:443/v1**"), "{t}");
        assert!(t.contains("`X-Api-Key` header"), "{t}");
        assert!(t.contains("Domain: **acme.io**"), "{t}");
        assert!(
            t.contains("Created 5 minutes ago by you (via the assistant)"),
            "{t}"
        );
        assert!(t.contains("`/secret acme <key>` within 10 minutes"), "{t}");
        let basic = describe_position(&ServicePosition::Basic {
            username: "bot".into(),
        });
        assert!(
            basic.contains("Basic") && basic.contains("`bot`"),
            "{basic}"
        );
        assert!(describe_position(&ServicePosition::Bearer).contains("Bearer"));
        assert!(describe_position(&ServicePosition::Body {
            field: "api_key".into()
        })
        .contains("`api_key`"));
        assert_eq!(
            describe_position(&ServicePosition::Query { param: "api_key".into() }),
            "the `api_key` query parameter of the request URL"
        );
        assert_eq!(
            describe_position(&ServicePosition::JsonBody { field: "api_key".into() }),
            "the `api_key` field of the JSON request body"
        );
        // an unrenderable name (markup) is replaced, never echoed
        assert!(!describe_position(&ServicePosition::Query { param: "a`**b".into() }).contains("**"));
    }

    #[test]
    fn age_wording() {
        assert_eq!(human_ago(Duration::from_secs(10)), "just now");
        assert_eq!(human_ago(Duration::from_secs(60)), "1 minute ago");
        assert_eq!(human_ago(Duration::from_secs(3 * 3600)), "3 hours ago");
        assert_eq!(human_ago(Duration::from_secs(2 * 86400)), "2 days ago");
    }

    #[test]
    fn write_failures_map_to_fixed_replies_without_detail() {
        use crate::secrets::writer::SecretWriteError;
        let ro = write_failure_reply(&SecretWriteError::ReadOnlyBackend);
        assert!(ro.contains("cannot store keys"), "{ro}");
        let un = write_failure_reply(&SecretWriteError::Unavailable(
            "tcp 10.0.0.1:8200 refused".into(),
        ));
        assert!(!un.contains("10.0.0.1"), "{un}");
        let rf = write_failure_reply(&SecretWriteError::Refused("policy xyz".into()));
        assert!(!rf.contains("xyz"), "{rf}");
    }

    #[test]
    fn only_active_and_pending_services_are_keyable() {
        assert!(keyable(&ServiceStatus::Active));
        assert!(keyable(&ServiceStatus::Pending));
        for s in [
            ServiceStatus::Rejected,
            ServiceStatus::Disabled,
            ServiceStatus::Deleting,
        ] {
            assert!(!keyable(&s));
        }
    }
}

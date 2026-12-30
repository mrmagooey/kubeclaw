//! Per-hook configuration of a capability manifest (`hook_config`, Forgejo #122 #123): a hook's own time budget and, for
//! `on_attachment`, a MIME filter. The shape is validated at PUT (coordinator `admin::validation`); a STORED value is never
//! re-validated (CLI-seeded rows skip validation), so every reader here is lenient: out-of-range budgets clamp, malformed MIME
//! entries are ignored, and nothing returns an error.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::hook_names::{canonical, declared_spelling, HookKind};

/// The budget a hook gets when its capability sets none.
pub const DEFAULT_BUDGET_SECS: u64 = 10;
/// Inclusive bounds of a configured budget (enforced at PUT, clamped on read).
pub const MIN_BUDGET_SECS: i64 = 1;
pub const MAX_BUDGET_SECS: i64 = 120;
/// Most MIME entries one `hook_config` may list (before deduplication).
pub const MAX_MIME_ENTRIES: usize = 16;

/// What a guard hook does when it malfunctions (spec 3.4). Never decides a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnError {
    Open,
    Closed,
}

impl OnError {
    pub fn as_str(self) -> &'static str {
        match self {
            OnError::Open => "open",
            OnError::Closed => "closed",
        }
    }
}

/// Who a guard hook runs for (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md D1, docs/specs/2026-12-29-v2-hook-scope-own-runs.md):
/// `Granted` is the grant rule (`invoke capability:<name>` under the channel ceiling), `All` is every principal, `OwnRuns` is the grant
/// rule limited to the inner calls of runs the capability itself started (`on_tool_call` and `on_tool_result` only). `Unknown` is a
/// stored value the reader does not understand: it could be an `all` with a typo, so the guard fails closed rather than reading as any
/// of the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookScope {
    Granted,
    All,
    OwnRuns,
    Unknown,
}

impl HookScope {
    pub fn as_str(self) -> &'static str {
        match self {
            HookScope::Granted => "granted",
            HookScope::All => "all",
            HookScope::OwnRuns => "own_runs",
            HookScope::Unknown => "unknown",
        }
    }
}

/// One hook's settings. All members optional; an empty object is the same as no entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<Vec<String>>,
    /// `on_turn_pre`, `on_turn_reply` and `on_turn_post` only: opt in to receiving the turn's text in the hook arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_text: Option<bool>,
    /// `on_turn_reply` only: opt in to receiving the turn's attachments and links (`rich`) in the hook arguments
    /// (docs/specs/2026-11-10-v2-reply-guard-rich.md section 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_rich: Option<bool>,
    /// `on_turn_pre`, `on_turn_reply` and `on_tool_result` only: `"open"` or `"closed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<String>,
    /// `on_tool_result` only: opt in to receiving the raw result content in the hook arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_content: Option<bool>,
    /// `on_turn_post` only: opt in to receiving the turn's tool and usage metadata (never arguments, results or text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_metadata: Option<bool>,
    /// `on_task_complete` only: opt in to receiving the finished task's result text (at most 16,000 characters) in the hook arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_result: Option<bool>,
    /// `on_attachment` only: also be sent attachments above 5 MiB, as a `handle` without `data` (docs/specs/2026-10-29-v2-small-interface-items.md C5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_handle: Option<bool>,
    /// `on_attachment` only: opt in to the coordinator storing the text this hook returns in `_meta["kubeclaw/retain"]`, per attachment, for
    /// `kubeclaw/read_attachment` (docs/specs/2026-11-08-v2-retained-attachment-text.md D4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain: Option<bool>,
    /// The four guard hooks only: `"granted"` (default), `"all"` (the guard runs for every principal; PUT admits it only with the extra
    /// `admin:roles` grant) or, on `on_tool_call` and `on_tool_result`, `"own_runs"` (only the inner calls of runs this capability
    /// started). Kept as stored; `scope_for` gives it meaning, and a value it cannot read is `HookScope::Unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Why a MIME filter entry is refused, or `None` when it is `type/*` or `type/subtype`: lowercase, no whitespace, no
/// parameters (`;`), not `*/*`.
pub fn mime_entry_error(entry: &str) -> Option<&'static str> {
    if entry.is_empty() {
        return Some("is empty");
    }
    if entry.chars().any(char::is_whitespace) {
        return Some("contains whitespace");
    }
    if entry.contains(';') {
        return Some("carries parameters (';')");
    }
    if entry.chars().any(|c| c.is_uppercase()) {
        return Some("is not lowercase");
    }
    if entry == "*/*" {
        return Some("is '*/*' (omit `mime` for images and audio only; list `application/*`, `text/*` or exact types to receive documents)");
    }
    let mut parts = entry.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(t), Some(s), None) if !t.is_empty() && !s.is_empty() && t != "*" => {
            if t.contains('*') || (s.contains('*') && s != "*") {
                Some("has a wildcard other than a trailing '/*'")
            } else {
                None
            }
        }
        _ => Some("is not 'type/*' or 'type/subtype'"),
    }
}

/// True when `mime` passes `filter`: `type/*` matches any MIME starting `type/`, any other entry matches exactly. An empty
/// filter matches nothing (callers hold `None` for "no filter").
pub fn mime_matches(filter: &[String], mime: &str) -> bool {
    filter.iter().any(|f| match f.strip_suffix('*') {
        Some(prefix) if prefix.ends_with('/') => mime.starts_with(prefix),
        _ => f == mime,
    })
}

/// Lenient read of the stored JSONB: within an entry a mistyped member is dropped (with a warning) and the other member kept. An entry
/// that is not an object is dropped, except for a guard hook: it may have hidden an `all` scope, so it reads as an entry whose scope
/// cannot be read (`HookScope::Unknown`, the guard fails closed). A whole value that is not an object reads that way for every guard
/// hook in `hooks` (the capability's declared hooks, keyed by the declared spelling) and as empty for every other hook.
pub fn hook_config_from_db(
    kind: &str,
    name: &str,
    hooks: &[String],
    value: serde_json::Value,
) -> BTreeMap<String, HookConfig> {
    let serde_json::Value::Object(map) = value else {
        tracing::warn!(kind, name, "stored hook_config is not an object; any declared guard hook fails closed");
        return HookKind::ALL
            .into_iter()
            .filter(|k| k.is_guard())
            .filter_map(|k| declared_spelling(hooks, k))
            .map(|spelling| (spelling.to_string(), unreadable_guard_entry()))
            .collect();
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let serde_json::Value::Object(members) = v else {
            if canonical(&k).is_some_and(HookKind::is_guard) {
                tracing::warn!(kind, name, hook = %k, "stored hook_config entry of a guard hook is not an object; the guard fails closed");
                out.insert(k, unreadable_guard_entry());
            } else {
                tracing::warn!(kind, name, hook = %k, "stored hook_config entry is not an object; ignored");
            }
            continue;
        };
        let mut c = HookConfig::default();
        for (m, mv) in members {
            match m.as_str() {
                "budget_secs" => match serde_json::from_value::<i64>(mv) {
                    Ok(b) => c.budget_secs = Some(b),
                    Err(_) => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config budget_secs is malformed; ignored")
                    }
                },
                "mime" => match serde_json::from_value::<Vec<String>>(mv) {
                    Ok(l) => c.mime = Some(l),
                    Err(_) => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config mime is malformed; ignored")
                    }
                },
                // Disclosure fails closed: a non-boolean reads as off.
                "include_text" => match mv {
                    serde_json::Value::Bool(b) => c.include_text = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config include_text is not a boolean; read as false")
                    }
                },
                // Disclosure fails closed, as include_text does.
                "include_rich" => match mv {
                    serde_json::Value::Bool(b) => c.include_rich = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config include_rich is not a boolean; read as false")
                    }
                },
                // Policy fails toward safe: anything that is not exactly "open"/"closed" reads as "closed". Ignored (with a
                // warning) on a kind that has no policy to configure.
                "on_error" => {
                    if !matches!(
                        canonical(&k),
                        Some(HookKind::OnTurnPre | HookKind::OnToolResult | HookKind::OnTurnReply | HookKind::OnToolCall)
                    ) {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config on_error is not allowed on this hook; ignored");
                    } else if let serde_json::Value::String(s) = &mv {
                        if s == "open" || s == "closed" {
                            c.on_error = Some(s.clone());
                        } else {
                            tracing::warn!(kind, name, hook = %k, "stored hook_config on_error is not \"open\" or \"closed\"; read as closed");
                            c.on_error = Some("closed".to_string());
                        }
                    } else {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config on_error is not a string; read as closed");
                        c.on_error = Some("closed".to_string());
                    }
                }
                // Disclosure fails closed, as include_text does.
                "include_content" => match mv {
                    serde_json::Value::Bool(b) => c.include_content = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config include_content is not a boolean; read as false")
                    }
                },
                // Disclosure fails closed, as include_text does.
                "include_metadata" => match mv {
                    serde_json::Value::Bool(b) => c.include_metadata = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config include_metadata is not a boolean; read as false")
                    }
                },
                // Disclosure fails closed, as include_text does.
                "include_result" => match mv {
                    serde_json::Value::Bool(b) => c.include_result = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config include_result is not a boolean; read as false")
                    }
                },
                // Disclosure fails closed, as include_text does: a non-boolean reads as off.
                "by_handle" => match mv {
                    serde_json::Value::Bool(b) => c.by_handle = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config by_handle is not a boolean; read as false")
                    }
                },
                // Writing derived text to the database is opt-in and fails closed: a non-boolean reads as off.
                "retain" => match mv {
                    serde_json::Value::Bool(b) => c.retain = Some(b),
                    _ => {
                        tracing::warn!(kind, name, hook = %k, "stored hook_config retain is not a boolean; read as false")
                    }
                },
                // A readable value is kept as stored. Anything else (an unknown string, a non-string) becomes "" and the stored value is
                // never kept or shown, so `scope_for` can tell an unreadable value from an absent one: an unreadable scope on a guard
                // fails closed, it never reads as granted.
                "scope" => {
                    let s = match mv {
                        serde_json::Value::String(s) if matches!(s.as_str(), "granted" | "all" | "own_runs") => s,
                        _ => {
                            tracing::warn!(kind, name, hook = %k, "stored hook_config scope is not \"granted\", \"all\" or \"own_runs\"");
                            String::new()
                        }
                    };
                    c.scope = Some(s);
                }
                _ => {
                    tracing::warn!(kind, name, hook = %k, member = %m, "stored hook_config has an unknown member; ignored")
                }
            }
        }
        out.insert(k, c);
    }
    out
}

/// What a guard entry that cannot be read becomes: a scope kept as the empty string (as a non-string scope is), so `scope_for` reads
/// `HookScope::Unknown`; every other member absent.
fn unreadable_guard_entry() -> HookConfig {
    HookConfig { scope: Some(String::new()), ..HookConfig::default() }
}

/// The entry for `kind`, whichever spelling keyed it (the first, in key order, if a seeded row has both).
pub fn entry_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> Option<&HookConfig> {
    config
        .iter()
        .find(|(k, _)| canonical(k) == Some(kind))
        .map(|(_, c)| c)
}

/// The effective budget: the configured one clamped to 1..=120 s, else the 10 s default.
pub fn budget_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> Duration {
    let budgeted = matches!(
        kind,
        HookKind::OnTurnPre
            | HookKind::OnTurnPost
            | HookKind::OnAttachment
            | HookKind::OnToolResult
            | HookKind::OnToolCall
            | HookKind::OnTurnReply
            | HookKind::OnTaskComplete
    );
    let secs = entry_for(config, kind)
        .filter(|_| budgeted) // lifecycle hooks have no budget; a seeded value is ignored
        .and_then(|c| c.budget_secs)
        .map_or(DEFAULT_BUDGET_SECS, |b| {
            b.clamp(MIN_BUDGET_SECS, MAX_BUDGET_SECS) as u64
        });
    Duration::from_secs(secs)
}

/// Whether `on_task_complete` opted in to receiving the task's result text: only that kind, only an exact `true`.
pub fn include_result_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnTaskComplete
        && entry_for(config, kind).and_then(|c| c.include_result) == Some(true)
}

/// Whether `on_attachment` opted in to large items (`by_handle`): only that kind, only an exact `true`.
pub fn by_handle_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnAttachment && entry_for(config, kind).and_then(|c| c.by_handle) == Some(true)
}

/// Whether `on_attachment` opted in to having the text it returns in `_meta["kubeclaw/retain"]` stored (`retain`): only that kind, only an
/// exact `true` (docs/specs/2026-11-08-v2-retained-attachment-text.md D4).
pub fn retain_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnAttachment && entry_for(config, kind).and_then(|c| c.retain) == Some(true)
}

/// Whether `kind`'s hook opted in to receiving the turn's text: only `on_turn_pre`, `on_turn_post` and `on_turn_reply`
/// honour it (each from its own entry), and only an explicit `true`.
pub fn include_text_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    matches!(
        kind,
        HookKind::OnTurnPre | HookKind::OnTurnPost | HookKind::OnTurnReply
    ) && entry_for(config, kind).and_then(|c| c.include_text) == Some(true)
}

/// Whether `on_turn_reply` opted in to receiving the turn's attachments and links (`include_rich`): only that kind, only an explicit
/// `true`, from either spelling's entry.
pub fn include_rich_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnTurnReply && entry_for(config, kind).and_then(|c| c.include_rich) == Some(true)
}

/// The failure policy of `kind`'s hook (spec 3.4). `on_attachment` is fixed closed and `on_turn_post` / lifecycle hooks fixed
/// open (a seeded value is ignored); `on_turn_pre` defaults open, `on_tool_result`, `on_turn_reply` and `on_tool_call` closed. A configured value that is not
/// exactly "open" reads as closed.
pub fn on_error_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> OnError {
    let default = match kind {
        HookKind::OnToolResult | HookKind::OnToolCall | HookKind::OnAttachment | HookKind::OnTurnReply => {
            OnError::Closed
        }
        _ => OnError::Open,
    };
    if !matches!(
        kind,
        HookKind::OnTurnPre | HookKind::OnToolResult | HookKind::OnTurnReply | HookKind::OnToolCall
    ) {
        return default;
    }
    match entry_for(config, kind).and_then(|c| c.on_error.as_deref()) {
        None => default,
        Some("open") => OnError::Open,
        Some(_) => OnError::Closed,
    }
}

/// The scope of `kind`'s hook, the one reader of the stored value's meaning. For a guard kind: none or `"granted"` is `Granted`, `"all"`
/// is `All`, `"own_runs"` is `OwnRuns` on `on_tool_call` and `on_tool_result` and `Unknown` on the other two guards, anything else
/// (including the `""` a non-string is stored as) is `Unknown`. Kind-gated like `include_text_for`: a seeded `scope` on `on_attachment`,
/// `on_turn_post`, `on_task_complete` or a lifecycle hook is never honoured, whatever it says.
pub fn scope_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> HookScope {
    if !kind.is_guard() {
        return HookScope::Granted;
    }
    match entry_for(config, kind).and_then(|c| c.scope.as_deref()) {
        None | Some("granted") => HookScope::Granted,
        Some("all") => HookScope::All,
        Some("own_runs") if matches!(kind, HookKind::OnToolCall | HookKind::OnToolResult) => HookScope::OwnRuns,
        Some(_) => HookScope::Unknown,
    }
}

/// The declared guard kinds that are mandatory (`scope_for` is `All`), in `HookKind::ALL` order. An entry for an undeclared hook has
/// no effect (it is refused at PUT; a stored one is inert). The one definition the validator, the PUT/DELETE permission check, the
/// warnings and the runtime share.
pub fn mandatory_guard_hooks(hooks: &[String], config: &BTreeMap<String, HookConfig>) -> Vec<HookKind> {
    HookKind::ALL
        .into_iter()
        .filter(|&k| k.is_guard() && declared_spelling(hooks, k).is_some() && scope_for(config, k) == HookScope::All)
        .collect()
}

/// The declared guard kinds whose replacement or deletion needs `admin:roles`: effective scope `All`, or `Unknown` (an unreadable value
/// may be an `all` with a typo), in `HookKind::ALL` order. `own_runs` and `granted` are not in it. Read from the OLD stored manifest of a
/// PUT or DELETE; the new manifest of a PUT keeps using [`mandatory_guard_hooks`] (an `Unknown` value cannot be PUT).
pub fn roles_guarded_hooks(hooks: &[String], config: &BTreeMap<String, HookConfig>) -> Vec<HookKind> {
    HookKind::ALL
        .into_iter()
        .filter(|&k| {
            k.is_guard()
                && declared_spelling(hooks, k).is_some()
                && matches!(scope_for(config, k), HookScope::All | HookScope::Unknown)
        })
        .collect()
}

/// Whether `on_tool_result` opted in to receiving the raw result content: only that kind, only an explicit `true`.
pub fn include_content_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnToolResult
        && entry_for(config, kind).and_then(|c| c.include_content) == Some(true)
}

/// Whether `on_turn_post` opted in to the tool and usage metadata: only that kind, only an explicit `true`.
pub fn include_metadata_for(config: &BTreeMap<String, HookConfig>, kind: HookKind) -> bool {
    kind == HookKind::OnTurnPost
        && entry_for(config, kind).and_then(|c| c.include_metadata) == Some(true)
}

/// The MIME filter: valid entries only, deduplicated in first-seen order, at most `MAX_MIME_ENTRIES` examined. `None` when
/// there is no filter or none of its entries is valid (a filter that cannot be read must not silence a hook).
pub fn mime_filter_for(
    config: &BTreeMap<String, HookConfig>,
    kind: HookKind,
) -> Option<Vec<String>> {
    if kind != HookKind::OnAttachment {
        return None; // only on_attachment honours a filter
    }
    let list = entry_for(config, kind)?.mime.as_ref()?;
    let mut out: Vec<String> = Vec::new();
    for e in list.iter().take(MAX_MIME_ENTRIES) {
        if mime_entry_error(e).is_none() && !out.contains(e) {
            out.push(e.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(v: serde_json::Value) -> BTreeMap<String, HookConfig> {
        hook_config_from_db("capability", "c", &[], v)
    }

    /// The four guard hooks and two others, declared in a mix of spellings.
    fn declared() -> Vec<String> {
        ["kubeclaw.on_turn_pre", "kubeclaw/on_tool_call", "kubeclaw.on_tool_result", "kubeclaw/on_turn_reply", "kubeclaw.on_attachment", "kubeclaw.on_turn_post"]
            .iter()
            .map(|h| h.to_string())
            .collect()
    }

    #[test]
    fn a_guard_entry_that_is_not_an_object_fails_closed_and_a_non_guard_one_is_dropped() {
        // `on_turn_post` carries the entry that must survive
        for kind in HookKind::ALL.into_iter().filter(|&k| k != HookKind::OnTurnPost) {
            for spelling in kind.spellings() {
                for bad in [json!("all"), json!(5), json!(null), json!(true), json!(["all"])] {
                    let c = hook_config_from_db("capability", "c", &declared(), json!({ (spelling): bad.clone(), "kubeclaw.on_turn_post": {"budget_secs": 7} }));
                    let want = if kind.is_guard() { HookScope::Unknown } else { HookScope::Granted };
                    assert_eq!(scope_for(&c, kind), want, "{spelling} = {bad}");
                    assert_eq!(c.contains_key(spelling), kind.is_guard(), "{spelling} = {bad}: kept only for a guard");
                    assert_eq!(budget_for(&c, HookKind::OnTurnPost), Duration::from_secs(7), "{spelling} = {bad}: the other entry survives");
                }
            }
        }
        // It counts like `all` for the admin:roles rule (declared only), never as mandatory.
        let c = hook_config_from_db("capability", "c", &declared(), json!({"kubeclaw.on_tool_call": "all", "kubeclaw.on_attachment": 1}));
        assert_eq!(roles_guarded_hooks(&declared(), &c), vec![HookKind::OnToolCall]);
        assert!(mandatory_guard_hooks(&declared(), &c).is_empty());
        assert!(roles_guarded_hooks(&[], &c).is_empty(), "an undeclared hook has no effect");
        // its other members read as absent: the kind's defaults
        assert_eq!(budget_for(&c, HookKind::OnToolCall), Duration::from_secs(DEFAULT_BUDGET_SECS));
        assert!(!include_content_for(&c, HookKind::OnToolResult));
    }

    #[test]
    fn a_hook_config_that_is_not_an_object_fails_every_declared_guard_closed() {
        for whole in [json!([1, 2]), json!("x"), json!(null), json!(3), json!(true)] {
            let c = hook_config_from_db("capability", "c", &declared(), whole.clone());
            for kind in HookKind::ALL {
                let want = if kind.is_guard() { HookScope::Unknown } else { HookScope::Granted };
                assert_eq!(scope_for(&c, kind), want, "{whole}: {kind:?}");
            }
            assert_eq!(
                roles_guarded_hooks(&declared(), &c),
                vec![HookKind::OnTurnPre, HookKind::OnToolResult, HookKind::OnToolCall, HookKind::OnTurnReply],
                "{whole}"
            );
            assert!(mandatory_guard_hooks(&declared(), &c).is_empty(), "{whole}");
            // keyed by the declared spelling only: no entry for a non-guard or an undeclared hook
            let keys: Vec<&str> = c.keys().map(String::as_str).collect();
            assert_eq!(keys, ["kubeclaw.on_tool_result", "kubeclaw.on_turn_pre", "kubeclaw/on_tool_call", "kubeclaw/on_turn_reply"], "{whole}");
            // nothing declared: nothing to fail
            assert!(hook_config_from_db("capability", "c", &[], whole.clone()).is_empty(), "{whole}");
            let only_post = hook_config_from_db("capability", "c", &["kubeclaw.on_turn_post".to_string()], whole.clone());
            assert!(only_post.is_empty(), "{whole}: a non-guard keeps today's rule");
        }
        // an object (even an empty one) is read as before
        let c = hook_config_from_db("capability", "c", &declared(), json!({}));
        assert!(c.is_empty());
        assert_eq!(scope_for(&c, HookKind::OnToolCall), HookScope::Granted);
    }

    /// The expected `scope_for` of a stored `value` (`None`: no `scope` member) on `kind` (spec 5.5).
    fn expected_scope(kind: HookKind, value: Option<&serde_json::Value>) -> HookScope {
        if !kind.is_guard() {
            return HookScope::Granted;
        }
        match value.map(|v| v.as_str()) {
            None | Some(Some("granted")) => HookScope::Granted,
            Some(Some("all")) => HookScope::All,
            Some(Some("own_runs")) if matches!(kind, HookKind::OnToolCall | HookKind::OnToolResult) => HookScope::OwnRuns,
            _ => HookScope::Unknown,
        }
    }

    #[test]
    fn scope_for_table() {
        let long = json!("a".repeat(200));
        let values = [
            None,
            Some(json!("granted")),
            Some(json!("all")),
            Some(json!("own_runs")),
            Some(json!("ALL")),
            Some(json!("own runs")),
            Some(json!("")),
            Some(long),
            Some(json!(7)),
            Some(json!(null)),
            Some(json!({"scope": "all"})),
        ];
        for kind in HookKind::ALL {
            for spelling in kind.spellings() {
                for value in &values {
                    let mut entry = json!({"budget_secs": 7});
                    if let Some(v) = value {
                        entry["scope"] = v.clone();
                    }
                    let c = cfg(json!({ (spelling): entry }));
                    assert_eq!(scope_for(&c, kind), expected_scope(kind, value.as_ref()), "{spelling} scope {value:?}");
                    assert_eq!(entry_for(&c, kind).and_then(|e| e.budget_secs), Some(7), "{spelling} {value:?}: the other member survives");
                }
            }
        }
        // the cells that matter most, spelled out
        let own = |k: HookKind| cfg(json!({ (k.dotted()): {"scope": "own_runs"} }));
        assert_eq!(scope_for(&own(HookKind::OnToolCall), HookKind::OnToolCall), HookScope::OwnRuns);
        assert_eq!(scope_for(&own(HookKind::OnToolResult), HookKind::OnToolResult), HookScope::OwnRuns);
        assert_eq!(scope_for(&own(HookKind::OnTurnPre), HookKind::OnTurnPre), HookScope::Unknown, "own_runs is not a turn scope");
        assert_eq!(scope_for(&own(HookKind::OnTurnReply), HookKind::OnTurnReply), HookScope::Unknown);
        assert_eq!(scope_for(&own(HookKind::OnAttachment), HookKind::OnAttachment), HookScope::Granted, "a non-guard ignores scope");
        let typo = cfg(json!({"kubeclaw/on_turn_pre": {"scope": "al"}}));
        assert_eq!(scope_for(&typo, HookKind::OnTurnPre), HookScope::Unknown, "a typo never reads as granted");
        // another hook's entry does not leak
        let all = cfg(json!({"kubeclaw.on_turn_pre": {"scope": "all"}}));
        assert_eq!(scope_for(&all, HookKind::OnToolCall), HookScope::Granted);
        assert_eq!(scope_for(&cfg(json!({})), HookKind::OnTurnPre), HookScope::Granted);
    }

    #[test]
    fn reader_keeps_a_readable_scope_and_blanks_any_other() {
        let read = |v: serde_json::Value| {
            let c = cfg(json!({"kubeclaw.on_tool_result": {"scope": v, "include_content": true}}));
            let e = entry_for(&c, HookKind::OnToolResult).cloned().expect("the entry survives");
            assert!(e.include_content == Some(true), "the other member survives");
            e.scope
        };
        assert_eq!(read(json!("own_runs")).as_deref(), Some("own_runs"));
        assert_eq!(read(json!("granted")).as_deref(), Some("granted"));
        assert_eq!(read(json!("all")).as_deref(), Some("all"));
        assert_eq!(read(json!("everyone")).as_deref(), Some(""), "an unknown string is never kept");
        assert_eq!(read(json!("")).as_deref(), Some(""));
        for non_string in [json!(7), json!(null), json!({"a": 1}), json!(true), json!(["all"])] {
            assert_eq!(read(non_string.clone()).as_deref(), Some(""), "{non_string}: a non-string is the empty string");
        }
        // a non-guard entry keeps its stored value too (it is inert: scope_for ignores it)
        let seeded = cfg(json!({"kubeclaw.on_attachment": {"scope": "own_runs"}}));
        assert_eq!(entry_for(&seeded, HookKind::OnAttachment).and_then(|c| c.scope.as_deref()), Some("own_runs"));
    }

    #[test]
    fn roles_guarded_hooks_is_all_or_unknown() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let hooks = s(&["kubeclaw.on_turn_pre", "kubeclaw/on_tool_call", "kubeclaw.on_tool_result", "kubeclaw.on_attachment"]);
        let case = |config: serde_json::Value| {
            let c = cfg(config);
            (roles_guarded_hooks(&hooks, &c), mandatory_guard_hooks(&hooks, &c))
        };
        assert_eq!(case(json!({"kubeclaw.on_turn_pre": {"scope": "all"}})), (vec![HookKind::OnTurnPre], vec![HookKind::OnTurnPre]));
        assert_eq!(case(json!({"kubeclaw.on_turn_pre": {"scope": "al"}})), (vec![HookKind::OnTurnPre], vec![]), "an unknown scope may be all");
        assert_eq!(case(json!({"kubeclaw.on_tool_call": {"scope": 3}})), (vec![HookKind::OnToolCall], vec![]), "so may a non-string");
        assert_eq!(case(json!({"kubeclaw.on_turn_pre": {"scope": "own_runs"}})), (vec![HookKind::OnTurnPre], vec![]), "own_runs on a turn hook is unknown");
        assert_eq!(case(json!({"kubeclaw.on_tool_call": {"scope": "own_runs"}})), (vec![], vec![]), "own_runs needs no roles");
        assert_eq!(case(json!({"kubeclaw.on_tool_result": {"scope": "granted"}})), (vec![], vec![]));
        assert_eq!(case(json!({"kubeclaw.on_turn_reply": {"scope": "all"}})), (vec![], vec![]), "an undeclared hook has no effect");
        assert_eq!(case(json!({"kubeclaw.on_attachment": {"scope": "all"}})), (vec![], vec![]), "a non-guard has no effect");
        assert_eq!(
            case(json!({
                "kubeclaw/on_tool_result": {"scope": "all"}, "kubeclaw.on_tool_call": {"scope": "x"}, "kubeclaw.on_turn_pre": {"scope": "granted"},
            })),
            (vec![HookKind::OnToolResult, HookKind::OnToolCall], vec![HookKind::OnToolResult]),
            "HookKind::ALL order"
        );
        assert!(roles_guarded_hooks(&s(&[]), &cfg(json!({"kubeclaw.on_turn_pre": {"scope": "x"}}))).is_empty());
    }

    #[test]
    fn hook_scope_as_str_values() {
        assert_eq!(HookScope::Granted.as_str(), "granted");
        assert_eq!(HookScope::All.as_str(), "all");
        assert_eq!(HookScope::OwnRuns.as_str(), "own_runs");
        assert_eq!(HookScope::Unknown.as_str(), "unknown");
    }

    #[test]
    fn scope_round_trips_and_is_omitted_when_unset() {
        let none = HookConfig { budget_secs: Some(5), ..Default::default() };
        assert_eq!(serde_json::to_value(&none).unwrap(), json!({"budget_secs": 5}), "an old manifest serialises byte-identically");
        let all: HookConfig = serde_json::from_value(json!({"scope": "all", "on_error": "closed"})).unwrap();
        assert_eq!(all.scope.as_deref(), Some("all"));
        assert_eq!(serde_json::to_value(&all).unwrap(), json!({"scope": "all", "on_error": "closed"}));
        assert!(serde_json::from_value::<HookConfig>(json!({"scope": "all", "bogus": 1})).is_err(), "deny_unknown_fields still holds");
    }

    #[test]
    fn mandatory_guard_hooks_honours_either_spelling_and_ignores_undeclared_and_non_guard_entries() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let config = cfg(json!({
            "kubeclaw.on_turn_reply": {"scope": "all"},   // declared as the slash spelling
            "kubeclaw/on_tool_call": {"scope": "all"},    // declared as the dotted spelling
            "kubeclaw.on_turn_pre": {"scope": "all"},     // NOT declared: no effect
            "kubeclaw.on_attachment": {"scope": "all"},   // not a guard: no effect
            "kubeclaw.on_tool_result": {"scope": "granted"},
        }));
        let hooks = s(&["kubeclaw/on_turn_reply", "kubeclaw.on_tool_call", "kubeclaw.on_attachment", "kubeclaw.on_tool_result"]);
        assert_eq!(mandatory_guard_hooks(&hooks, &config), vec![HookKind::OnToolCall, HookKind::OnTurnReply]);
        assert!(mandatory_guard_hooks(&s(&[]), &config).is_empty(), "nothing declared, nothing mandatory");
        assert!(mandatory_guard_hooks(&hooks, &cfg(json!({}))).is_empty());
    }

    #[test]
    fn by_handle_is_read_leniently_fails_closed_and_is_honoured_on_on_attachment_only() {
        let on = cfg(json!({"kubeclaw.on_attachment": {"by_handle": true}}));
        assert!(by_handle_for(&on, HookKind::OnAttachment));
        let slash = cfg(json!({"kubeclaw/on_attachment": {"by_handle": true}}));
        assert!(by_handle_for(&slash, HookKind::OnAttachment), "either spelling keys the entry");
        for bad in [json!("yes"), json!("true"), json!(1), json!(null), json!([true]), json!({}), json!(false)] {
            let c = cfg(json!({"kubeclaw.on_attachment": {"by_handle": bad, "budget_secs": 7}}));
            assert!(!by_handle_for(&c, HookKind::OnAttachment), "{bad}: only an exact JSON true counts");
            assert_eq!(budget_for(&c, HookKind::OnAttachment), Duration::from_secs(7), "the other member survives");
        }
        assert!(!by_handle_for(&cfg(json!({})), HookKind::OnAttachment));
        // another kind never honours it, even when a seeded row carries it
        let seeded = cfg(json!({"kubeclaw.on_turn_pre": {"by_handle": true}}));
        assert!(!by_handle_for(&seeded, HookKind::OnTurnPre));
        assert!(!by_handle_for(&on, HookKind::OnTurnPre), "the on_attachment entry does not leak to another kind");
    }

    #[test]
    fn retain_for_reads_only_an_exact_true_on_on_attachment() {
        let on = cfg(json!({"kubeclaw.on_attachment": {"retain": true}}));
        assert!(retain_for(&on, HookKind::OnAttachment));
        let slash = cfg(json!({"kubeclaw/on_attachment": {"retain": true}}));
        assert!(retain_for(&slash, HookKind::OnAttachment), "either spelling keys the entry");
        assert!(!retain_for(&cfg(json!({"kubeclaw.on_attachment": {"retain": false}})), HookKind::OnAttachment));
        assert!(!retain_for(&cfg(json!({"kubeclaw.on_attachment": {"budget_secs": 5}})), HookKind::OnAttachment), "absent");
        assert!(!retain_for(&cfg(json!({})), HookKind::OnAttachment));
        // another kind never honours it, even when a seeded row carries it
        for kind in [HookKind::OnTurnPre, HookKind::OnTurnPost, HookKind::OnToolResult, HookKind::OnToolCall, HookKind::OnTurnReply, HookKind::OnTaskComplete] {
            let seeded = cfg(json!({ kind.dotted(): {"retain": true} }));
            assert!(!retain_for(&seeded, kind), "{kind:?}");
            assert!(!retain_for(&on, kind), "the on_attachment entry does not leak to {kind:?}");
        }
    }

    #[test]
    fn hook_config_from_db_drops_a_non_boolean_retain_with_a_warn() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let sink = buf.clone();
        let sub = tracing_subscriber::fmt().with_writer(move || sink.clone()).with_ansi(false).with_max_level(tracing::Level::WARN).finish();
        tracing::subscriber::with_default(sub, || {
            for bad in [json!("yes"), json!("true"), json!(1), json!(null), json!([true]), json!({})] {
                let before = buf.0.lock().unwrap().len();
                let c = cfg(json!({"kubeclaw.on_attachment": {"retain": bad.clone(), "budget_secs": 7}}));
                let logged = String::from_utf8(buf.0.lock().unwrap()[before..].to_vec()).unwrap();
                assert!(logged.contains("WARN") && logged.contains("retain is not a boolean"), "{bad}: warned, got {logged:?}");
                assert!(!retain_for(&c, HookKind::OnAttachment), "{bad}: only an exact JSON true counts");
                assert_eq!(budget_for(&c, HookKind::OnAttachment), Duration::from_secs(7), "{bad}: the other member survives");
                assert_eq!(entry_for(&c, HookKind::OnAttachment).unwrap().retain, None, "{bad}: dropped, not stored as false");
            }
            // positive control: the reader does keep a well-formed value, without a warn
            let before = buf.0.lock().unwrap().len();
            let ok = cfg(json!({"kubeclaw.on_attachment": {"retain": true, "budget_secs": 7}}));
            assert_eq!(entry_for(&ok, HookKind::OnAttachment).unwrap().retain, Some(true));
            assert_eq!(buf.0.lock().unwrap().len(), before, "a well-formed value does not warn");
        });
    }

    #[test]
    fn retain_round_trips_through_serde_and_is_omitted_when_absent() {
        let c: HookConfig = serde_json::from_value(json!({"retain": true, "mime": ["application/pdf"]})).unwrap();
        assert_eq!(c.retain, Some(true));
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({"mime": ["application/pdf"], "retain": true}));
        let none: HookConfig = serde_json::from_value(json!({"mime": ["application/pdf"]})).unwrap();
        assert!(serde_json::to_value(&none).unwrap().get("retain").is_none(), "an absent member is not serialized");
        assert!(serde_json::from_value::<HookConfig>(json!({"retain": "yes"})).is_err(), "a string is a type error");
        assert!(serde_json::from_value::<HookConfig>(json!({"retain": null})).is_ok(), "null deserializes to None (the schema refuses it at PUT)");
    }

    #[test]
    fn include_result_is_read_leniently_and_fails_closed() {
        let on = cfg(json!({"kubeclaw.on_task_complete": {"include_result": true}}));
        assert!(include_result_for(&on, HookKind::OnTaskComplete));
        let slash = cfg(json!({"kubeclaw/on_task_complete": {"include_result": true}}));
        assert!(include_result_for(&slash, HookKind::OnTaskComplete), "either spelling keys the entry");
        for bad in [json!("yes"), json!("true"), json!(1), json!(null), json!([true]), json!({}), json!(false)] {
            let c = cfg(json!({"kubeclaw.on_task_complete": {"include_result": bad, "budget_secs": 7}}));
            assert!(!include_result_for(&c, HookKind::OnTaskComplete), "{bad}: only an exact JSON true counts");
            assert_eq!(budget_for(&c, HookKind::OnTaskComplete), Duration::from_secs(7), "the other member survives");
        }
        assert!(!include_result_for(&cfg(json!({})), HookKind::OnTaskComplete));
        // another kind never honours it, even when a seeded row carries it
        let seeded = cfg(json!({"kubeclaw.on_turn_post": {"include_result": true}}));
        assert!(!include_result_for(&seeded, HookKind::OnTurnPost));
    }

    #[test]
    fn budget_for_on_task_complete_defaults_to_ten_and_clamps() {
        assert_eq!(budget_for(&cfg(json!({})), HookKind::OnTaskComplete), Duration::from_secs(10));
        for (raw, want) in [(0, 1), (-5, 1), (1, 1), (120, 120), (121, 120), (9999, 120)] {
            let c = cfg(json!({"kubeclaw.on_task_complete": {"budget_secs": raw}}));
            assert_eq!(budget_for(&c, HookKind::OnTaskComplete), Duration::from_secs(want), "{raw}");
        }
        // control: the lifecycle hooks still ignore a seeded budget
        let life = cfg(json!({"kubeclaw.on_principal_erased": {"budget_secs": 25}}));
        assert_eq!(budget_for(&life, HookKind::OnPrincipalErased), Duration::from_secs(10));
    }

    #[test]
    fn mime_entries_follow_the_rules() {
        for ok in ["image/*", "image/png", "application/pdf", "text/*"] {
            assert_eq!(mime_entry_error(ok), None, "{ok}");
        }
        for bad in [
            "",
            "*/*",
            "Image/png",
            "image/png; q=1",
            "image/png ",
            " image/png",
            "image",
            "image/",
            "/png",
            "*/png",
            "im*/png",
            "image/p*",
            "a/b/c",
        ] {
            assert!(mime_entry_error(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn mime_matches_prefix_or_exact() {
        let f = vec!["image/*".to_string(), "application/pdf".to_string()];
        assert!(mime_matches(&f, "image/png"));
        assert!(mime_matches(&f, "application/pdf"));
        assert!(!mime_matches(&f, "application/pdfx"));
        assert!(!mime_matches(&f, "imagex/png"));
        assert!(!mime_matches(&f, "text/plain"));
        assert!(!mime_matches(&[], "text/plain"));
    }

    #[test]
    fn budget_defaults_clamps_and_accepts_either_spelling() {
        let c = cfg(json!({}));
        assert_eq!(budget_for(&c, HookKind::OnTurnPre), Duration::from_secs(10));
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"budget_secs": 0},
            "kubeclaw/on_turn_post": {"budget_secs": 999},
            "kubeclaw/on_attachment": {"budget_secs": 7},
        }));
        assert_eq!(budget_for(&c, HookKind::OnTurnPre), Duration::from_secs(1));
        assert_eq!(
            budget_for(&c, HookKind::OnTurnPost),
            Duration::from_secs(120)
        );
        assert_eq!(
            budget_for(&c, HookKind::OnAttachment),
            Duration::from_secs(7)
        );
        let c = cfg(json!({"kubeclaw.on_turn_pre": {"budget_secs": -5}}));
        assert_eq!(budget_for(&c, HookKind::OnTurnPre), Duration::from_secs(1));
    }

    #[test]
    fn include_text_is_on_only_for_an_explicit_true_on_the_turn_hooks() {
        for spelling in ["kubeclaw.on_turn_pre", "kubeclaw/on_turn_pre"] {
            let c = cfg(json!({ spelling: {"include_text": true} }));
            assert!(include_text_for(&c, HookKind::OnTurnPre), "{spelling}");
            let c = cfg(json!({ spelling: {"include_text": false} }));
            assert!(!include_text_for(&c, HookKind::OnTurnPre), "{spelling}");
        }
        assert!(!include_text_for(&cfg(json!({})), HookKind::OnTurnPre));
        assert!(!include_text_for(
            &cfg(json!({"kubeclaw.on_turn_pre": {}})),
            HookKind::OnTurnPre
        ));
        // Each turn hook reads only its own entry.
        let c = cfg(json!({"kubeclaw.on_turn_post": {"include_text": true}}));
        assert!(include_text_for(&c, HookKind::OnTurnPost));
        assert!(!include_text_for(&c, HookKind::OnTurnPre));
        let c = cfg(json!({"kubeclaw.on_turn_pre": {"include_text": true}}));
        assert!(include_text_for(&c, HookKind::OnTurnPre));
        assert!(!include_text_for(&c, HookKind::OnTurnPost));
        // Seeded on a kind that does not honour it: never.
        let c = cfg(json!({"kubeclaw.on_attachment": {"include_text": true}}));
        assert!(!include_text_for(&c, HookKind::OnAttachment));
    }

    #[test]
    fn on_turn_post_include_text_follows_the_same_rules() {
        for spelling in ["kubeclaw.on_turn_post", "kubeclaw/on_turn_post"] {
            let c = cfg(json!({ spelling: {"include_text": true} }));
            assert!(include_text_for(&c, HookKind::OnTurnPost), "{spelling}");
            let c = cfg(json!({ spelling: {"include_text": false} }));
            assert!(!include_text_for(&c, HookKind::OnTurnPost), "{spelling}");
        }
        assert!(!include_text_for(&cfg(json!({})), HookKind::OnTurnPost));
        let c = cfg(json!({"kubeclaw.on_turn_post": {"include_text": "yes", "budget_secs": 5}}));
        assert!(!include_text_for(&c, HookKind::OnTurnPost));
        assert_eq!(budget_for(&c, HookKind::OnTurnPost), Duration::from_secs(5));
    }

    #[test]
    fn malformed_include_text_reads_false_and_keeps_the_rest() {
        for bad in [json!("yes"), json!(1), json!(null), json!([true])] {
            let c = cfg(json!({"kubeclaw.on_turn_pre": {"include_text": bad, "budget_secs": 5}}));
            assert!(!include_text_for(&c, HookKind::OnTurnPre), "{bad}");
            assert_eq!(budget_for(&c, HookKind::OnTurnPre), Duration::from_secs(5));
        }
    }

    #[test]
    fn include_rich_is_on_only_for_an_explicit_true_on_the_reply_hook() {
        for spelling in ["kubeclaw.on_turn_reply", "kubeclaw/on_turn_reply"] {
            let c = cfg(json!({ spelling: {"include_rich": true} }));
            assert!(include_rich_for(&c, HookKind::OnTurnReply), "{spelling}");
            let c = cfg(json!({ spelling: {"include_rich": false} }));
            assert!(!include_rich_for(&c, HookKind::OnTurnReply), "{spelling}");
        }
        assert!(!include_rich_for(&cfg(json!({})), HookKind::OnTurnReply));
        assert!(!include_rich_for(&cfg(json!({"kubeclaw.on_turn_reply": {}})), HookKind::OnTurnReply));
        // a stored non-boolean reads as off and keeps the other member
        for bad in [json!("yes"), json!(1), json!(null), json!([true]), json!({"x": true})] {
            let c = cfg(json!({"kubeclaw.on_turn_reply": {"include_rich": bad, "budget_secs": 5}}));
            assert!(!include_rich_for(&c, HookKind::OnTurnReply), "{bad}");
            assert_eq!(budget_for(&c, HookKind::OnTurnReply), Duration::from_secs(5), "{bad}: the other member survives");
        }
        // a seeded include_rich on any other hook is never honoured, and the reply entry does not leak to other kinds
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"include_rich": true},
            "kubeclaw.on_turn_post": {"include_rich": true},
            "kubeclaw.on_tool_result": {"include_rich": true},
        }));
        for k in [HookKind::OnTurnReply, HookKind::OnTurnPre, HookKind::OnTurnPost, HookKind::OnToolResult] {
            assert!(!include_rich_for(&c, k), "{k:?}");
        }
        let c = cfg(json!({"kubeclaw.on_turn_reply": {"include_rich": true}}));
        for k in [HookKind::OnTurnPre, HookKind::OnTurnPost, HookKind::OnToolResult, HookKind::OnAttachment] {
            assert!(!include_rich_for(&c, k), "{k:?}");
        }
    }

    #[test]
    fn include_rich_serde_round_trips_and_refuses_a_non_boolean() {
        let c = HookConfig { include_rich: Some(true), ..Default::default() };
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({"include_rich": true}));
        assert_eq!(serde_json::to_value(HookConfig::default()).unwrap(), json!({}), "absent is not serialised");
        assert_eq!(serde_json::from_value::<HookConfig>(json!({"include_rich": false})).unwrap().include_rich, Some(false));
        assert_eq!(serde_json::from_value::<HookConfig>(json!({"include_rich": null})).unwrap().include_rich, None);
        for bad in [json!("yes"), json!(1)] {
            assert!(serde_json::from_value::<HookConfig>(json!({"include_rich": bad.clone()})).is_err(), "{bad}");
        }
    }

    #[test]
    fn mime_filter_dedupes_and_ignores_malformed() {
        let c = cfg(json!({"kubeclaw.on_attachment": {"mime":
            ["image/*", "image/*", "BAD", "*/*", "application/pdf"]}}));
        assert_eq!(
            mime_filter_for(&c, HookKind::OnAttachment),
            Some(vec!["image/*".to_string(), "application/pdf".to_string()])
        );
        let c = cfg(json!({"kubeclaw.on_attachment": {"mime": ["BAD", "*/*"]}}));
        assert_eq!(mime_filter_for(&c, HookKind::OnAttachment), None);
        let c = cfg(json!({"kubeclaw.on_attachment": {"mime": []}}));
        assert_eq!(mime_filter_for(&c, HookKind::OnAttachment), None);
        assert_eq!(
            mime_filter_for(&cfg(json!({})), HookKind::OnAttachment),
            None
        );
    }

    #[test]
    fn malformed_stored_values_never_error() {
        assert!(cfg(json!([1, 2])).is_empty());
        assert!(cfg(json!("x")).is_empty());
        // Wrong types / unknown members drop that entry only.
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"budget_secs": "ten"},
            "kubeclaw.on_turn_post": {"budget_secs": 5},
            "kubeclaw.on_attachment": {"mime": "image/*"},
            "kubeclaw/on_principal_erased": {"bogus": 1},
        }));
        assert_eq!(budget_for(&c, HookKind::OnTurnPost), Duration::from_secs(5));
        assert_eq!(budget_for(&c, HookKind::OnTurnPre), Duration::from_secs(10));
        assert_eq!(mime_filter_for(&c, HookKind::OnAttachment), None);
        assert!(!cfg(json!({"kubeclaw.on_turn_post": 5})).contains_key("kubeclaw.on_turn_post"));
    }

    #[test]
    fn a_mistyped_member_drops_only_that_member() {
        for bad in [json!("soon"), json!(1.5)] {
            let c =
                cfg(json!({"kubeclaw.on_attachment": {"budget_secs": bad, "mime": ["image/*"]}}));
            assert_eq!(
                mime_filter_for(&c, HookKind::OnAttachment),
                Some(vec!["image/*".to_string()])
            );
            assert_eq!(
                budget_for(&c, HookKind::OnAttachment),
                Duration::from_secs(10)
            );
        }
        let c = cfg(json!({"kubeclaw.on_attachment": {"budget_secs": 7, "mime": "image/*"}}));
        assert_eq!(
            budget_for(&c, HookKind::OnAttachment),
            Duration::from_secs(7)
        );
        assert_eq!(mime_filter_for(&c, HookKind::OnAttachment), None);
    }

    #[test]
    fn accessors_are_guarded_by_kind() {
        let c = cfg(json!({
            "kubeclaw.on_principal_erased": {"budget_secs": 25, "mime": ["image/*"]},
            "kubeclaw.on_turn_pre": {"mime": ["image/*"]},
            "kubeclaw.on_attachment": {"mime": ["image/*"]}
        }));
        assert_eq!(
            budget_for(&c, HookKind::OnPrincipalErased),
            Duration::from_secs(10)
        );
        assert_eq!(mime_filter_for(&c, HookKind::OnPrincipalErased), None);
        assert_eq!(mime_filter_for(&c, HookKind::OnTurnPre), None);
        assert!(mime_filter_for(&c, HookKind::OnAttachment).is_some());
    }

    #[test]
    fn on_error_defaults_per_kind_and_is_honoured_only_where_allowed() {
        let c = cfg(json!({}));
        assert_eq!(on_error_for(&c, HookKind::OnTurnPre), OnError::Open);
        assert_eq!(on_error_for(&c, HookKind::OnToolResult), OnError::Closed);
        assert_eq!(on_error_for(&c, HookKind::OnAttachment), OnError::Closed);
        assert_eq!(on_error_for(&c, HookKind::OnTurnPost), OnError::Open);
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"on_error": "closed"},
            "kubeclaw/on_tool_result": {"on_error": "open"},
        }));
        assert_eq!(on_error_for(&c, HookKind::OnTurnPre), OnError::Closed);
        assert_eq!(on_error_for(&c, HookKind::OnToolResult), OnError::Open);
        // Stored on a kind that does not allow it: ignored (attachment stays closed, post stays open).
        let c = cfg(json!({
            "kubeclaw.on_attachment": {"on_error": "open"},
            "kubeclaw.on_turn_post": {"on_error": "closed"},
            "kubeclaw.on_principal_erased": {"on_error": "closed"},
        }));
        assert_eq!(on_error_for(&c, HookKind::OnAttachment), OnError::Closed);
        assert_eq!(on_error_for(&c, HookKind::OnTurnPost), OnError::Open);
        assert_eq!(on_error_for(&c, HookKind::OnPrincipalErased), OnError::Open);
    }

    #[test]
    fn a_malformed_stored_on_error_reads_closed_never_an_error() {
        for bad in [
            json!("close"),
            json!("OPEN"),
            json!(1),
            json!(null),
            json!(true),
            json!({}),
            json!([]),
        ] {
            let c = cfg(json!({
                "kubeclaw.on_turn_pre": {"on_error": bad.clone()},
                "kubeclaw.on_tool_result": {"on_error": bad.clone()},
            }));
            assert_eq!(
                on_error_for(&c, HookKind::OnTurnPre),
                OnError::Closed,
                "{bad}"
            );
            assert_eq!(
                on_error_for(&c, HookKind::OnToolResult),
                OnError::Closed,
                "{bad}"
            );
        }
    }

    #[test]
    fn include_content_is_on_only_for_an_explicit_true_on_tool_result() {
        for spelling in ["kubeclaw.on_tool_result", "kubeclaw/on_tool_result"] {
            let on = cfg(json!({ spelling: {"include_content": true} }));
            assert!(include_content_for(&on, HookKind::OnToolResult));
            let off = cfg(json!({ spelling: {"include_content": false} }));
            assert!(!include_content_for(&off, HookKind::OnToolResult));
            // disclosure fails closed on a non-boolean
            let bad = cfg(json!({ spelling: {"include_content": "yes"} }));
            assert!(!include_content_for(&bad, HookKind::OnToolResult));
        }
        assert!(!include_content_for(
            &cfg(json!({})),
            HookKind::OnToolResult
        ));
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"include_content": true},
            "kubeclaw.on_tool_result": {"include_content": true},
        }));
        assert!(!include_content_for(&c, HookKind::OnTurnPre));
        assert!(!include_content_for(&c, HookKind::OnTurnPost));
    }

    #[test]
    fn budget_applies_to_on_tool_result() {
        assert_eq!(
            budget_for(&cfg(json!({})), HookKind::OnToolResult),
            Duration::from_secs(10)
        );
        let c = cfg(json!({"kubeclaw.on_tool_result": {"budget_secs": 145}}));
        assert_eq!(
            budget_for(&c, HookKind::OnToolResult),
            Duration::from_secs(120)
        );
        let c = cfg(json!({"kubeclaw/on_tool_result": {"budget_secs": 4}}));
        assert_eq!(
            budget_for(&c, HookKind::OnToolResult),
            Duration::from_secs(4)
        );
    }

    #[test]
    fn hook_config_members_deserialize_and_unknown_ones_are_refused() {
        let c: HookConfig =
            serde_json::from_value(json!({"on_error": "closed", "include_content": true})).unwrap();
        assert_eq!(c.on_error.as_deref(), Some("closed"));
        assert_eq!(c.include_content, Some(true));
        assert!(serde_json::from_value::<HookConfig>(json!({"on_err": "closed"})).is_err());
        assert_eq!(
            serde_json::to_value(HookConfig::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn include_metadata_is_on_only_for_an_explicit_true_on_on_turn_post() {
        for spelling in ["kubeclaw.on_turn_post", "kubeclaw/on_turn_post"] {
            let c = cfg(json!({ spelling: {"include_metadata": true} }));
            assert!(include_metadata_for(&c, HookKind::OnTurnPost), "{spelling}");
            let c = cfg(json!({ spelling: {"include_metadata": false} }));
            assert!(
                !include_metadata_for(&c, HookKind::OnTurnPost),
                "{spelling}"
            );
        }
        assert!(!include_metadata_for(&cfg(json!({})), HookKind::OnTurnPost));
        // Stored on any other kind (a seeded row skips PUT validation): never honoured.
        let c = cfg(json!({
            "kubeclaw.on_turn_pre": {"include_metadata": true},
            "kubeclaw.on_turn_reply": {"include_metadata": true},
            "kubeclaw.on_tool_result": {"include_metadata": true},
        }));
        for k in [
            HookKind::OnTurnPre,
            HookKind::OnTurnReply,
            HookKind::OnToolResult,
        ] {
            assert!(!include_metadata_for(&c, k), "{k:?}");
        }
    }

    #[test]
    fn a_non_boolean_include_metadata_reads_false() {
        for bad in [json!("yes"), json!(1), json!(null), json!([]), json!({})] {
            let c = cfg(
                json!({"kubeclaw.on_turn_post": {"include_metadata": bad, "include_text": true}}),
            );
            assert!(!include_metadata_for(&c, HookKind::OnTurnPost));
            assert!(
                include_text_for(&c, HookKind::OnTurnPost),
                "the other member survives"
            );
        }
    }

    #[test]
    fn the_reply_hook_defaults_closed_honours_open_and_takes_budget_and_include_text() {
        assert_eq!(
            on_error_for(&cfg(json!({})), HookKind::OnTurnReply),
            OnError::Closed
        );
        let c = cfg(
            json!({"kubeclaw/on_turn_reply": {"on_error": "open", "budget_secs": 30, "include_text": true}}),
        );
        assert_eq!(on_error_for(&c, HookKind::OnTurnReply), OnError::Open);
        assert_eq!(
            budget_for(&c, HookKind::OnTurnReply),
            Duration::from_secs(30)
        );
        assert!(include_text_for(&c, HookKind::OnTurnReply));
        assert_eq!(
            budget_for(&cfg(json!({})), HookKind::OnTurnReply),
            Duration::from_secs(10)
        );
        // a malformed stored on_error reads closed, as for the other guard kinds
        let c = cfg(json!({"kubeclaw.on_turn_reply": {"on_error": "OPEN"}}));
        assert_eq!(on_error_for(&c, HookKind::OnTurnReply), OnError::Closed);
        // include_text is still off for the kinds that never honoured it
        assert!(!include_text_for(
            &cfg(json!({"kubeclaw.on_tool_result": {"include_text": true}})),
            HookKind::OnToolResult
        ));
    }

    #[test]
    fn on_error_stored_on_a_kind_that_does_not_allow_it_is_still_ignored() {
        let c = cfg(json!({"kubeclaw.on_turn_post": {"on_error": "closed"}}));
        assert_eq!(on_error_for(&c, HookKind::OnTurnPost), OnError::Open);
        assert!(entry_for(&c, HookKind::OnTurnPost)
            .unwrap()
            .on_error
            .is_none());
        let c = cfg(json!({"kubeclaw.on_turn_reply": {"on_error": "open"}}));
        assert_eq!(
            entry_for(&c, HookKind::OnTurnReply)
                .unwrap()
                .on_error
                .as_deref(),
            Some("open")
        );
    }

    #[test]
    fn on_tool_call_budget_and_on_error_follow_the_guard_rules() {
        let c = cfg(json!({}));
        assert_eq!(budget_for(&c, HookKind::OnToolCall), Duration::from_secs(10));
        assert_eq!(on_error_for(&c, HookKind::OnToolCall), OnError::Closed, "closed is the default");
        let c = cfg(json!({"kubeclaw/on_tool_call": {"budget_secs": 120, "on_error": "open"}}));
        assert_eq!(budget_for(&c, HookKind::OnToolCall), Duration::from_secs(120));
        assert_eq!(on_error_for(&c, HookKind::OnToolCall), OnError::Open);
        for (stored, want) in [(999, 120), (0, 1), (-5, 1)] {
            let c = cfg(json!({"kubeclaw.on_tool_call": {"budget_secs": stored}}));
            assert_eq!(budget_for(&c, HookKind::OnToolCall), Duration::from_secs(want), "{stored}");
        }
        for bad in [json!("bogus"), json!("OPEN"), json!(true), json!(null)] {
            let c = cfg(json!({"kubeclaw.on_tool_call": {"on_error": bad}}));
            assert_eq!(
                on_error_for(&c, HookKind::OnToolCall),
                OnError::Closed,
                "{bad}: anything but exactly open reads closed"
            );
        }
        // the other members mean nothing on this hook
        let c = cfg(json!({"kubeclaw.on_tool_call": {"include_text": true, "include_content": true, "by_handle": true}}));
        assert!(!include_text_for(&c, HookKind::OnToolCall));
        assert!(!include_content_for(&c, HookKind::OnToolCall));
        assert!(!by_handle_for(&c, HookKind::OnToolCall));
    }
}

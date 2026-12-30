//! Loads `capability_manifest` rows (`crates/store/migrations/0003_registry.sql`)
//! for the turn loop's visible-tool-list step. Sibling to how `jobs.rs`
//! (coordinator crate) loads `tool_manifest` -- this module only queries
//! and maps the row; it does not decide visibility or authorization.

/// Mirrors the `capability_manifest` row. `image` and `credentials` exist
/// on the table (a capability runs as a long-running workload with its own
/// credential grant, spec §6) but the turn loop's visible-tool-list step
/// only needs `name`, `endpoint` and `hooks` -- `hooks` names the
/// `kubeclaw/`-prefixed tools a capability offers that must be hidden from
/// the model (Task 5 consumes them, this task only filters them out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRow {
    pub name: String,
    pub endpoint: String,
    pub hooks: Vec<String>,
    /// Operator `per_user` service template names this capability spends per user (forgejo #118); the names reaching
    /// the `ToolSource::Capability` arm.
    pub user_credentials: Vec<String>,
    pub uses: crate::registry::Uses,
    pub identity_claims: Option<crate::registry::IdentityClaimsDecl>,
    /// Per-hook settings (forgejo #122 #123), read leniently; use `hook_budget` / `hook_mime_filter`.
    pub hook_config: std::collections::BTreeMap<String, crate::hook_config::HookConfig>,
    /// Own tool names (or `"*"`) whose calls need the user's /approve (spec 3.2); read leniently.
    pub approval_tools: Vec<String>,
    /// Own tool names (or `"*"`) whose calls may run concurrently with other opted-in calls of one model reply
    /// (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.3); read leniently.
    pub parallel_tools: Vec<String>,
    /// Set = every dial of this capability goes through the broker (docs/specs/2026-11-09-v2-capability-upstream.md); `hooks` is
    /// then always empty. An empty credential means the stored value was unusable: consumers refuse it.
    pub upstream: Option<crate::registry::Upstream>,
    /// Tool policy (docs/specs/2026-11-09-v2-capability-tools.md): `None` = every tool the server lists. A damaged stored value is
    /// `allow: Some([])` (see `tools_from_db`).
    pub tools: Option<crate::registry::ToolPolicy>,
    /// Per-tool `tools/call` timeouts in seconds by raw tool name (docs/specs/2026-12-24-v2-long-running-tools.md LT2); read leniently.
    pub tool_timeouts: std::collections::BTreeMap<String, u32>,
}

impl CapabilityRow {
    /// Whether a call to this capability's own tool `raw_tool` needs the user's approval (spec 3.2): `"*"` or an exact,
    /// case-sensitive item. Hooks never reach this (they are not model-visible).
    pub fn approval_gated(&self, raw_tool: &str) -> bool {
        crate::registry::approval_list_gates(&self.approval_tools, raw_tool)
    }

    /// Whether a call to this capability's own tool `raw_tool` is opted in to concurrent execution (`"*"` or an exact,
    /// case-sensitive item of `parallel_tools`). A gated call is still a barrier: see `approval_gated`.
    pub fn parallel_allowed(&self, raw_tool: &str) -> bool {
        crate::registry::parallel_list_allows(&self.parallel_tools, raw_tool)
    }

    /// The time budget of this capability's `kind` hook: its configured `budget_secs` clamped to 1..=120 s, else 10 s.
    pub fn hook_budget(&self, kind: crate::hook_names::HookKind) -> std::time::Duration {
        crate::hook_config::budget_for(&self.hook_config, kind)
    }

    /// The MIME filter of this capability's `kind` hook (only `on_attachment` honours one): the valid entries,
    /// deduplicated; `None` = no filter (images and audio only; a document needs an explicit entry), which is also the answer when no entry is valid.
    pub fn hook_mime_filter(&self, kind: crate::hook_names::HookKind) -> Option<Vec<String>> {
        crate::hook_config::mime_filter_for(&self.hook_config, kind)
    }

    /// Whether this capability's `kind` hook opted in to receiving the turn's text (`include_text`; `on_turn_pre`,
    /// `on_turn_reply` and `on_turn_post`).
    pub fn hook_include_text(&self, hook: crate::hook_names::HookKind) -> bool {
        crate::hook_config::include_text_for(&self.hook_config, hook)
    }

    /// Whether this capability's `on_turn_reply` opted in to receiving the turn's attachments and links (`include_rich`).
    pub fn hook_include_rich(&self, hook: crate::hook_names::HookKind) -> bool {
        crate::hook_config::include_rich_for(&self.hook_config, hook)
    }

    /// The failure policy of this capability's `kind` hook (`hook_config.on_error` or the kind's default).
    pub fn hook_on_error(&self, kind: crate::hook_names::HookKind) -> crate::hook_config::OnError {
        crate::hook_config::on_error_for(&self.hook_config, kind)
    }

    /// Who this capability's `kind` guard hook runs for (`hook_config.scope`, read by `hook_config::scope_for`: `Granted` when unset,
    /// `Unknown` for a stored value a guard kind cannot read).
    pub fn hook_scope(&self, kind: crate::hook_names::HookKind) -> crate::hook_config::HookScope {
        crate::hook_config::scope_for(&self.hook_config, kind)
    }

    /// Whether this capability's `on_tool_result` opted in to receiving the raw result content (`include_content`).
    pub fn hook_include_content(&self, kind: crate::hook_names::HookKind) -> bool {
        crate::hook_config::include_content_for(&self.hook_config, kind)
    }

    /// Whether this capability's `on_turn_post` opted in to the tool and usage metadata (`include_metadata`).
    pub fn hook_include_metadata(&self, kind: crate::hook_names::HookKind) -> bool {
        crate::hook_config::include_metadata_for(&self.hook_config, kind)
    }

    /// Whether this capability's `on_attachment` opted in to large attachments (`by_handle`).
    pub fn hook_by_handle(&self, kind: crate::hook_names::HookKind) -> bool {
        crate::hook_config::by_handle_for(&self.hook_config, kind)
    }

    /// Whether this capability's `on_attachment` opted in to having its `_meta["kubeclaw/retain"]` text stored (`retain`).
    pub fn hook_retain(&self, kind: crate::hook_names::HookKind) -> bool {
        crate::hook_config::retain_for(&self.hook_config, kind)
    }
}

/// (name, endpoint, hooks, user_credentials, uses, identity_claims, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts)
type CapabilitySqlRow = (
    String,
    String,
    Vec<String>,
    Vec<String>,
    serde_json::Value,
    Option<serde_json::Value>,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
    serde_json::Value,
);

fn into_row(
    (name, endpoint, hooks, user_credentials, uses, identity_claims, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts): CapabilitySqlRow,
) -> CapabilityRow {
    let uses = crate::registry::uses_from_db("capability", &name, uses);
    let identity_claims =
        crate::registry::identity_claims_from_db("capability", &name, identity_claims);
    let hook_config = crate::hook_config::hook_config_from_db("capability", &name, &hooks, hook_config);
    let approval_tools = crate::registry::approval_tools_from_db(&name, approval_tools);
    let parallel_tools = crate::registry::parallel_tools_from_db(&name, parallel_tools);
    let upstream = crate::registry::upstream_from_db(&name, upstream);
    let tools = crate::registry::tools_from_db(&name, tools);
    let tool_timeouts = crate::registry::tool_timeouts_from_db(&name, &tool_timeouts);
    // An upstream capability is never a hook target (the admin route refuses the combination; a stored row is not re-validated),
    // so no hook caller can dial it directly with the KubeClaw identity token.
    let hooks = if upstream.is_some() { Vec::new() } else { hooks };
    CapabilityRow {
        name,
        endpoint,
        hooks,
        user_credentials,
        uses,
        identity_claims,
        hook_config,
        approval_tools,
        parallel_tools,
        upstream,
        tools,
        tool_timeouts,
    }
}

pub async fn load_all_capability_manifests(
    pool: &sqlx::PgPool,
) -> anyhow::Result<Vec<CapabilityRow>> {
    let rows: Vec<CapabilitySqlRow> = sqlx::query_as(
        "SELECT name, endpoint, hooks, user_credentials, uses, identity_claims, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts FROM capability_manifest",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(into_row).collect())
}

/// One capability by name; `None` when it is not registered (the lifecycle worker gives up on such a row).
pub async fn load_capability_manifest(
    pool: &sqlx::PgPool,
    name: &str,
) -> anyhow::Result<Option<CapabilityRow>> {
    let row: Option<CapabilitySqlRow> = sqlx::query_as(
        "SELECT name, endpoint, hooks, user_credentials, uses, identity_claims, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts FROM capability_manifest WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(into_row))
}

/// C7 layer 1 (docs/specs/2026-10-29-v2-small-interface-items.md): whether ANY registered capability declares `kubeclaw.on_attachment`
/// (either spelling) with `hook_config.<spelling>.by_handle` exactly JSON `true`. A global question on purpose: the blob server knows only
/// the channel instance, not the principal. Compared as jsonb, never cast, so a seeded `"true"` or `1` is false and cannot abort the
/// query. An error is the CALLER's to treat as "refuse the upload": a failed check must never accept.
pub async fn any_by_handle_attachment_hook(pool: &sqlx::PgPool) -> anyhow::Result<bool> {
    let hooks: Vec<String> = crate::hook_names::HookKind::OnAttachment
        .spellings()
        .iter()
        .map(|s| s.to_string())
        .collect();
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM capability_manifest m WHERE m.upstream IS NULL AND m.hooks && $1::text[] AND ( \
             COALESCE((m.hook_config -> 'kubeclaw.on_attachment' -> 'by_handle') = 'true'::jsonb, false) \
             OR COALESCE((m.hook_config -> 'kubeclaw/on_attachment' -> 'by_handle') = 'true'::jsonb, false)))",
    )
    .bind(&hooks)
    .fetch_one(pool)
    .await?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(items: &[&str]) -> CapabilityRow {
        CapabilityRow {
            name: "c".into(),
            endpoint: "http://c".into(),
            hooks: vec![],
            user_credentials: vec![],
            uses: Default::default(),
            identity_claims: None,
            hook_config: Default::default(),
            approval_tools: items.iter().map(|s| s.to_string()).collect(),
            parallel_tools: Vec::new(),
            upstream: None,
            tools: None,
            tool_timeouts: Default::default(),
        }
    }

    #[test]
    fn hook_scope_reads_the_stored_scope_per_kind() {
        use crate::hook_config::HookScope;
        use crate::hook_names::HookKind;
        let row = into_row((
            "g".to_string(),
            "http://g/mcp".to_string(),
            vec![
                "kubeclaw.on_turn_pre".to_string(),
                "kubeclaw.on_tool_call".to_string(),
                "kubeclaw/on_tool_result".to_string(),
                "kubeclaw.on_turn_reply".to_string(),
            ],
            vec![],
            serde_json::json!({}),
            None,
            serde_json::json!({
                "kubeclaw.on_turn_pre": {"scope": "all"},
                "kubeclaw/on_tool_result": {"scope": "own_runs"},
                "kubeclaw.on_turn_reply": {"scope": "everyone"},
            }),
            serde_json::json!([]),
            serde_json::json!([]),
            None,
            None,
            serde_json::json!({}),
        ));
        assert_eq!(row.hook_scope(HookKind::OnTurnPre), HookScope::All);
        assert_eq!(row.hook_scope(HookKind::OnToolCall), HookScope::Granted, "a hook without an entry is granted");
        assert_eq!(row.hook_scope(HookKind::OnToolResult), HookScope::OwnRuns);
        assert_eq!(row.hook_scope(HookKind::OnTurnReply), HookScope::Unknown, "an unreadable scope is its own value");
    }

    #[test]
    fn approval_gated_matches_exact_names_and_star_case_sensitively() {
        assert!(row(&["echo"]).approval_gated("echo"));
        assert!(row(&["*"]).approval_gated("anything"));
        assert!(!row(&["echo"]).approval_gated("other"));
        assert!(!row(&["Echo"]).approval_gated("echo"));
        assert!(!row(&["echo"]).approval_gated("Echo"));
        assert!(!row(&[]).approval_gated("echo"));
    }

    #[test]
    fn parallel_allowed_matches_exact_names_and_star_case_sensitively() {
        let with = |items: &[&str]| CapabilityRow { parallel_tools: items.iter().map(|s| s.to_string()).collect(), ..row(&[]) };
        assert!(with(&["sleep"]).parallel_allowed("sleep"));
        assert!(with(&["*"]).parallel_allowed("anything"));
        assert!(!with(&["sleep"]).parallel_allowed("other"));
        assert!(!with(&["Sleep"]).parallel_allowed("sleep"));
        assert!(!with(&[]).parallel_allowed("sleep"));
        // "gated wins" is the caller's rule: the two predicates are independent here
        let both = CapabilityRow { parallel_tools: vec!["send".into()], approval_tools: vec!["send".into()], ..row(&[]) };
        assert!(both.parallel_allowed("send") && both.approval_gated("send"));
    }

    #[test]
    fn hook_retain_reads_the_rows_own_on_attachment_entry() {
        use crate::hook_names::HookKind;
        let mut r = row(&[]);
        assert!(!r.hook_retain(HookKind::OnAttachment));
        r.hook_config = crate::hook_config::hook_config_from_db("capability", "c", &[], serde_json::json!({"kubeclaw/on_attachment": {"retain": true}}));
        assert!(r.hook_retain(HookKind::OnAttachment) && !r.hook_retain(HookKind::OnTurnPre));
        r.hook_config = crate::hook_config::hook_config_from_db("capability", "c", &[], serde_json::json!({"kubeclaw.on_attachment": {"retain": false}}));
        assert!(!r.hook_retain(HookKind::OnAttachment));
    }

    #[test]
    fn hook_by_handle_reads_the_rows_own_on_attachment_entry() {
        use crate::hook_names::HookKind;
        let mut r = row(&[]);
        assert!(!r.hook_by_handle(HookKind::OnAttachment));
        r.hook_config = crate::hook_config::hook_config_from_db("capability", "c", &[], serde_json::json!({"kubeclaw/on_attachment": {"by_handle": true}}));
        assert!(r.hook_by_handle(HookKind::OnAttachment) && !r.hook_by_handle(HookKind::OnTurnPre));
    }
}

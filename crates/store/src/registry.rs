//! Registry writes for tool, capability and channel manifests (spec
//! docs/specs/2026-09-24-v2-registry-manifests.md, R9). `put_*` upserts by
//! name/type; `get_*`/`list_*`/`delete_*` are plain reads/deletes.
//! Sibling to `identity.rs`/`capability.rs`'s pattern: this module only
//! queries and writes rows -- it does not authorize, validate against a
//! JSON Schema, or log a change. Those are the admin routes' job
//! (crates/coordinator/src/admin/).
//!
//! The turn loop's own per-turn reads (`turn/tools.rs`,
//! `kubeclaw_store::capability::load_all_capability_manifests`,
//! `turn/hooks.rs`) are UNCHANGED by this module and keep reading these
//! same tables directly -- R6 (no cache) means a `put_*` here is visible
//! on the very next turn with no restart.
//!
//! `serde_json::Value` is bound/fetched directly for the `jsonb` columns
//! (not cast to `::text`), the same pattern `conversation.rs` already uses
//! in this crate -- unlike the coordinator crate, this crate's `sqlx`
//! dependency already carries the "json" feature.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::BTreeSet;

fn default_json_object() -> serde_json::Value {
    serde_json::json!({})
}

/// What a manifest may call through the workload gateway (spec §4.2).
///
/// `deny_unknown_fields` means adding a field needs a coordinated rollout: an
/// older binary reading a manifest that carries the newer key treats it as
/// "declares nothing" (fail-closed, with a `warn!`), not as an ignored extra.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uses {
    #[serde(default)]
    pub llm: bool,
    /// May call `POST /v1/embeddings` through the workload gateway (G4). Omitted from the
    /// serialised JSONB when false, so manifests that do not declare it are unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub embeddings: bool,
    /// May call `POST /v1/chat/completions` through the workload gateway (G4b). Omitted from the
    /// serialised JSONB when false, so manifests that do not declare it are unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub chat: bool,
    /// May fetch the attachments of the conversation it acts for through `GET /v1/attachments/:handle` (attachment
    /// handles, A13). Omitted from the serialised JSONB when false, so manifests that do not declare it are unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attachments: bool,
    /// May report background tasks through `_meta["kubeclaw/task"]` (G5b). Capability manifests only
    /// (the tool schema refuses it). Omitted from the serialised JSONB when false. NOT a gateway target,
    /// so `is_empty` ignores it: declaring `tasks` alone mints no turn delegation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tasks: bool,
    /// May send a short plain-text notice to a user who switched it on for this capability, through `POST /v1/notices`
    /// (capability manifests only; the tool schema refuses it). Omitted from the serialised JSONB when false. NOT a
    /// gateway target, so `is_empty` ignores it like `tasks`: declaring `notices` alone mints no turn delegation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub notices: bool,
    /// May read, list and delete the files its own background work left under `/work/out` through `GET /v1/exports`
    /// (docs/specs/2026-12-30-v2-run-file-export.md; capability manifests only). Omitted from the serialised JSONB when false. NOT a
    /// gateway target, so `is_empty` ignores it like `tasks`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exports: bool,
    /// The operator's model-spend ceiling for every task this capability creates (capability manifests only; the
    /// tool schema refuses it). A capability may only narrow it with `budget` in its task metadata. Omitted from the
    /// serialised JSONB when absent. Not a gateway target, so `is_empty` ignores it like `tasks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_budget: Option<TaskBudgetDecl>,
    /// The operator's per-task nested-call limit for this capability (capability manifests only; the tool schema
    /// refuses it). It can only narrow the deployment limit, never raise it. An integer from 1 to 100000. Omitted from
    /// the serialised JSONB when absent. Not a gateway target, so `is_empty` ignores it like `tasks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_calls_per_task: Option<u32>,
    /// Subagent profiles this capability may start through `POST /v1/agent-runs` (gateway-started runs, G3). Capability
    /// manifests only (the tool schema refuses it). Omitted from the serialised JSONB when empty. A gateway target, so
    /// `is_empty` counts it: the capability needs a turn delegation to reach the endpoint. Names are validated on PUT
    /// (`uses_name_errors`): profile-name shape, at most [`MAX_USES_AGENTS`], no duplicates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentUse>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// A declared task budget: the manifest's `uses.task_budget` and the `budget` member of task metadata share this shape.
/// Each member is an integer from 1 to [`MAX_BUDGET_VALUE`](crate::task_budget::MAX_BUDGET_VALUE); at least one is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskBudgetDecl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_microusd: Option<u64>,
}

impl TaskBudgetDecl {
    fn member_ok(v: Option<u64>) -> bool {
        v.is_none_or(|n| (1..=crate::task_budget::MAX_BUDGET_VALUE as u64).contains(&n))
    }

    /// At least one member, and each member present within range.
    pub fn valid(&self) -> bool {
        (self.tokens.is_some() || self.cost_microusd.is_some())
            && Self::member_ok(self.tokens)
            && Self::member_ok(self.cost_microusd)
    }

    pub fn tokens_valid(&self) -> bool {
        Self::member_ok(self.tokens)
    }

    pub fn cost_valid(&self) -> bool {
        Self::member_ok(self.cost_microusd)
    }

    /// The ceilings a new task stores: per member, the smaller of the manifest's and the body's values that are
    /// present. `None` when neither side sets any member. A body can narrow a manifest ceiling, never widen it.
    pub fn effective(manifest: Option<&Self>, body: Option<&Self>) -> Option<crate::task_budget::TaskBudgetValues> {
        let pick = |m: Option<u64>, b: Option<u64>| -> Option<i64> {
            let v = match (m, b) {
                (Some(m), Some(b)) => Some(m.min(b)),
                (m, b) => m.or(b),
            };
            v.map(|n| n.clamp(1, crate::task_budget::MAX_BUDGET_VALUE as u64) as i64)
        };
        let tokens = pick(manifest.and_then(|d| d.tokens), body.and_then(|d| d.tokens));
        let cost_microusd = pick(manifest.and_then(|d| d.cost_microusd), body.and_then(|d| d.cost_microusd));
        (tokens.is_some() || cost_microusd.is_some()).then_some(crate::task_budget::TaskBudgetValues { tokens, cost_microusd })
    }
}

/// One `uses.agents` entry: a bare profile name, or `{profile, tools?, approvals?, scoped?}`. `tools` is a ceiling that narrows the tools
/// of capability-started runs (it never widens the profile); `approvals: true` lets a background run the capability starts park
/// on an approval; `scoped: true` makes a target scope mandatory for those runs. The string form re-serialises byte-identically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentUse {
    Name(String),
    Scoped(ScopedAgentUse),
}

/// The object form of an [`AgentUse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedAgentUse {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub approvals: bool,
    /// `scoped: true`: every run this capability starts needs a target scope on its task (a run without one is refused).
    #[serde(default, skip_serializing_if = "is_false")]
    pub scoped: bool,
}

impl AgentUse {
    pub fn profile(&self) -> &str {
        match self {
            AgentUse::Name(p) => p,
            AgentUse::Scoped(s) => &s.profile,
        }
    }

    /// The tool-pattern ceiling, `None` for the bare-name form and for an object entry without `tools`.
    pub fn ceiling(&self) -> Option<&[String]> {
        match self {
            AgentUse::Name(_) => None,
            AgentUse::Scoped(s) => s.tools.as_deref(),
        }
    }

    /// Whether the operator opted this profile in to approvals for the capability's background runs.
    pub fn approvals(&self) -> bool {
        match self {
            AgentUse::Name(_) => false,
            AgentUse::Scoped(s) => s.approvals,
        }
    }

    /// Whether the operator requires a target scope for every background run the capability starts.
    pub fn scoped(&self) -> bool {
        match self {
            AgentUse::Name(_) => false,
            AgentUse::Scoped(s) => s.scoped,
        }
    }
}

impl From<&str> for AgentUse {
    fn from(profile: &str) -> Self {
        AgentUse::Name(profile.to_string())
    }
}

/// The most profiles a manifest may list in `uses.agents`.
pub const MAX_USES_AGENTS: usize = 20;

/// The most capabilities a manifest may list in `uses.capabilities`. A stored manifest over it lists, and may call, only the first
/// 32 in sorted order (gateway `tools/list` and `tools/call` agree); re-registering it fails validation until trimmed.
pub const MAX_USES_CAPABILITIES: usize = 32;

fn is_false(b: &bool) -> bool {
    !*b
}

impl Uses {
    /// The `uses.agents` entry for `profile`, in either form.
    pub fn agent_entry(&self, profile: &str) -> Option<&AgentUse> {
        self.agents.iter().find(|a| a.profile() == profile)
    }

    /// `attachments` and `agents` count (each is a gateway target); `tasks`, `notices` and `exports` do not.
    pub fn is_empty(&self) -> bool {
        !self.llm && !self.embeddings && !self.chat && !self.attachments && self.agents.is_empty() && self.capabilities.is_empty()
    }
}

/// Decode a `uses` JSONB read from the DB. A malformed value fails closed
/// (declares nothing) but is logged, so a corrupt row is visible to an
/// operator rather than silently stripping a manifest's authority.
pub fn uses_from_db(kind: &str, name: &str, value: serde_json::Value) -> Uses {
    serde_json::from_value(value).unwrap_or_else(|e| {
        tracing::warn!(
            manifest_kind = kind, manifest = ?name, error = %e,
            "malformed uses JSONB; treating as declaring nothing"
        );
        Uses::default()
    })
}

/// A groups filter: `prefixes` and `sources` are independent dimensions, each
/// absent = unrestricted (spec §3.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GroupsDecl {
    Flag(bool),
    Filter(GroupFilter),
}

/// What a manifest declares it wants to learn about the charged principal
/// (spec §3.2). Absent/NULL declares nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityClaimsDecl {
    #[serde(default)]
    pub username: bool,
    #[serde(default)]
    pub email: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<GroupsDecl>,
    /// Opt-in: the identity token carries `conversation_kind` (`"direct"` / `"group"`). A conversation fact, not user data:
    /// it never makes the mint read the principal row (`reads_principal_attributes`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conversation_kind: bool,
}

/// Spec §4.6 normal form of a groups declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupsForm {
    None,
    All,
    Filtered {
        prefixes: Option<BTreeSet<String>>,
        sources: Option<BTreeSet<String>>,
    },
}

impl IdentityClaimsDecl {
    pub fn groups_form(&self) -> GroupsForm {
        match &self.groups {
            None | Some(GroupsDecl::Flag(false)) => GroupsForm::None,
            Some(GroupsDecl::Flag(true)) => GroupsForm::All,
            Some(GroupsDecl::Filter(f)) => {
                // The admin route refuses a filter with neither key; a row that got
                // here anyway (seed, hand edit) discloses nothing, never everything.
                if f.prefixes.is_none() && f.sources.is_none() {
                    return GroupsForm::None;
                }
                GroupsForm::Filtered {
                    prefixes: f.prefixes.as_ref().map(|v| v.iter().cloned().collect()),
                    sources: f.sources.as_ref().map(|v| v.iter().cloned().collect()),
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.username && !self.email && self.groups_form() == GroupsForm::None && !self.conversation_kind
    }

    /// Whether minting this declaration needs the principal's username, email or groups. `conversation_kind` does not.
    pub fn reads_principal_attributes(&self) -> bool {
        self.username || self.email || self.groups_form() != GroupsForm::None
    }
}

/// Decode an `identity_claims` JSONB read from the DB. SQL NULL declares nothing;
/// a malformed value fails closed (declares nothing) but is logged, so a corrupt
/// row is visible to an operator rather than silently stripping a declaration.
pub fn identity_claims_from_db(
    kind: &str,
    name: &str,
    value: Option<serde_json::Value>,
) -> Option<IdentityClaimsDecl> {
    let value = value?;
    match serde_json::from_value(value) {
        Ok(decl) => Some(decl),
        Err(e) => {
            tracing::warn!(
                manifest_kind = kind, manifest = ?name, error = %e,
                "malformed identity_claims JSONB; treating as declaring nothing"
            );
            None
        }
    }
}

/// A tool's `background: { deadline_seconds, reporting? }` declaration (G5c; `reporting`:
/// docs/specs/2026-10-30-v2-task-progress-and-output.md 4.1): the tool always runs as a detached Job. `reporting` lets the Job post
/// progress notes and spill a large final output through the workload gateway; it is omitted from JSON when false so a plain
/// declaration serialises exactly as before.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BackgroundDecl {
    pub deadline_seconds: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reporting: bool,
}

/// The folded `background` column (`{"deadline_seconds": n, "reporting": bool}` or NULL; see `TOOL_COLUMNS`). A deadline outside
/// `u32` (a hand edit past the table CHECK) is loud and ignores the whole declaration, never "foreground by luck".
pub fn background_from_db(tool: &str, v: Option<serde_json::Value>) -> Option<BackgroundDecl> {
    let v = v?;
    let reporting = v.get("reporting").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let deadline = v
        .get("deadline_seconds")
        .and_then(serde_json::Value::as_i64)
        .and_then(|d| u32::try_from(d).ok());
    match deadline {
        Some(deadline_seconds) => Some(BackgroundDecl { deadline_seconds, reporting }),
        None => {
            tracing::warn!(tool = ?tool, value = %v, "a tool row carries an out-of-range background declaration; ignoring it");
            None
        }
    }
}

/// A tool's `run_as: { uid, gid }` declaration (docs/specs/2026-10-27-v2-tool-pod-small.md M1): the non-root ids the
/// Job runs as, with `fsGroup` following the gid. Both are required and at least 1 (the schema and the table CHECKs).
///
/// The cap is deliberate end to end: `u32` here, an `INTEGER` column and the schema maximum of 2147483647 all agree.
/// That is below Kubernetes' int64 ids, and it keeps the `ping_group_range` of "0 2147483647" covering every gid.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunAs {
    pub uid: u32,
    pub gid: u32,
}

/// The folded `run_as` column (`{"uid": n, "gid": n}` or NULL). A value that does not parse or carries a zero id (a
/// hand edit that bypassed the CHECK) is ignored with a WARN: the Job then runs as 65532, never at a higher privilege.
pub fn run_as_from_db(tool: &str, v: Option<serde_json::Value>) -> Option<RunAs> {
    let v = v?;
    match serde_json::from_value::<RunAs>(v.clone()) {
        Ok(r) if r.uid >= 1 && r.gid >= 1 => Some(r),
        _ => {
            tracing::warn!(tool = ?tool, value = %v, "a tool row carries an invalid run_as; ignoring it");
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolManifest {
    pub name: String,
    pub image: String,
    pub description: String,
    pub args_json_schema: serde_json::Value,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default = "default_json_object")]
    pub resources: serde_json::Value,
    pub timeout_seconds: i32,
    pub needs_workspace: bool,
    #[serde(default)]
    pub uses: Uses,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_claims: Option<IdentityClaimsDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<BackgroundDecl>,
    /// `user_services: true` (spec 5.1): the tool's own schema has a string param `service`, resolved at dispatch among the
    /// caller's own services (and templates the tool does not already name). See `0036_tool_user_services.sql`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub user_services: bool,
    /// `requires_approval: true` (docs/specs/2026-10-22-v2-tool-approval.md 3.1): every call is held for the user's /approve.
    /// Always serialized, so GET returns an explicit `false`.
    #[serde(default)]
    pub requires_approval: bool,
    /// `parallel_safe: true` (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.1): the operator vouches that concurrent calls of this
    /// tool are safe, so a call may run beside the other opted-in calls of one model reply. Always serialized, so GET returns an
    /// explicit `false`. Ignored for a background or approval-gated tool.
    #[serde(default)]
    pub parallel_safe: bool,
    /// `scratch_mib` (docs/specs/2026-10-25-v2-tool-scratch.md 4.1): MiB of private writable disk at `/tmp`; absent = 256.
    /// Stored as submitted; the operator ceiling is applied at dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_mib: Option<u32>,
    /// `run_as` (docs/specs/2026-10-27-v2-tool-pod-small.md 4.1): the non-root uid and gid the Job runs as; absent =
    /// 65532:65532.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,
    /// `shm_mib` (same spec): MiB of memory-backed `/dev/shm`; absent = the runtime default. Stored as submitted; the
    /// operator ceiling is applied at dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_mib: Option<u32>,
    /// `exec` (docs/specs/2026-11-26-v2-exec-templates.md E2/E3): a command template. Absent = a wrapper tool exactly as before.
    /// Stored as submitted JSON; the coordinator validates it at registration and parses it where it loads the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<serde_json::Value>,
    /// `volumes` (docs/specs/2026-11-26-v2-managed-volumes.md V4): managed volume mounts. Empty = none (stored as NULL), serialised
    /// away so a plain tool reads exactly as before. The admin route validates paths, classes and the read-only rule.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::volume::VolumeDecl>,
    /// `network: "profile"` (docs/specs/2026-10-26-v2-egress-profiles.md, amendment 2027-01-01): the tool needs an operator egress
    /// profile binding, and every call is refused until one names it. Absent = not declared (stored as NULL), serialised away so an
    /// undeclared tool reads exactly as before. It declares a requirement only: it never says what the pod may reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<ToolNetwork>,
}

/// A tool manifest's declared egress requirement (`tool_manifest.network`). `profile` is the only value: the same word a sandbox
/// manifest uses for "needs an operator binding under its key; refused without one".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolNetwork {
    Profile,
}

impl ToolNetwork {
    /// The stored and serialised value.
    pub fn as_str(self) -> &'static str {
        match self {
            ToolNetwork::Profile => "profile",
        }
    }
}

/// Reads `tool_manifest.network`. NULL is "not declared". `profile` is `Profile`; any other value (a hand edit past the CHECK) is
/// logged and read as `Profile`: requiring a binding refuses the call, while reading "not declared" would run it silently
/// unprofiled.
pub fn tool_network_from_db(tool: &str, v: Option<&str>) -> Option<ToolNetwork> {
    match v? {
        "profile" => Some(ToolNetwork::Profile),
        other => {
            tracing::warn!(tool = ?tool, value = other, "a tool row carries an unknown network; reading it as profile");
            Some(ToolNetwork::Profile)
        }
    }
}

/// Whether an `approval_tools` list gates the capability's own tool `raw`: `"*"` or an exact, case-sensitive item.
/// The one copy of the predicate (the turn loop's `CapabilityRow` and the workload gateway both call it).
pub fn approval_list_gates(items: &[String], raw: &str) -> bool {
    list_matches(items, raw)
}

/// Whether a `parallel_tools` list opts the capability's own tool `raw` in to concurrent calls: `"*"` or an exact, case-sensitive item
/// (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.3). Same shape as `approval_list_gates`; a call is still a barrier when it is also gated.
pub fn parallel_list_allows(items: &[String], raw: &str) -> bool {
    list_matches(items, raw)
}

fn list_matches(items: &[String], raw: &str) -> bool {
    items.iter().any(|i| i == "*" || i == raw)
}

/// Where a capability's MCP traffic goes when it is NOT dialled directly (docs/specs/2026-11-09-v2-capability-upstream.md section 3):
/// the broker catalog `Host` entry whose credential the broker stamps. Validated at the admin route; read closed everywhere else
/// (`upstream_from_db`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub credential: String,
}

/// Reads `capability_manifest.upstream`. SQL NULL and JSON null are "no upstream". Any other value that is not exactly
/// `{"credential": "<non-empty string>"}` is returned as an `Upstream` with an EMPTY credential, never as `None`: a damaged column
/// must not turn an upstream-routed capability into a direct one (that would send the KubeClaw identity token to an external server).
/// Consumers refuse an empty credential.
pub fn upstream_from_db(capability: &str, value: Option<serde_json::Value>) -> Option<Upstream> {
    let v = value.filter(|v| !v.is_null())?;
    match serde_json::from_value::<Upstream>(v) {
        Ok(u) if !u.credential.is_empty() => Some(u),
        _ => {
            tracing::error!(capability, "capability_manifest.upstream is malformed; the capability stays upstream-routed with no usable credential and every call is refused");
            Some(Upstream { credential: String::new() })
        }
    }
}

/// A capability's tool policy (docs/specs/2026-11-09-v2-capability-tools.md section 3): which of its server's tools the model may see
/// (`allow`), the digest each listed tool must have (`pins`), and the description the model reads instead of the server's
/// (`descriptions`). Validated at the admin route; read closed everywhere else (`tools_from_db`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolPolicy {
    /// `None` = every tool; `Some([])` = no tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pins: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub descriptions: std::collections::BTreeMap<String, String>,
}

/// The one normalisation applied before storing and comparing: a policy with no `allow` and empty `pins` and `descriptions` is
/// absent (so `tools: {}` and `{pins: {}}` equal no policy); `allow: []` is a real policy (allow nothing) and is kept.
pub fn normalize_tools(tools: Option<ToolPolicy>) -> Option<ToolPolicy> {
    tools.filter(|p| p.allow.is_some() || !p.pins.is_empty() || !p.descriptions.is_empty())
}

/// Reads `capability_manifest.tools`. SQL NULL, JSON null and an empty object are "no policy". Any other value that is not exactly
/// a valid `ToolPolicy` object reads as allow-nothing, never as `None`: a damaged column must not turn a restricted capability into
/// an unrestricted one. Non-objects are refused before serde, whose derived struct deserializer would accept an array.
pub fn tools_from_db(capability: &str, value: Option<serde_json::Value>) -> Option<ToolPolicy> {
    let v = value.filter(|v| !v.is_null())?;
    let parsed = if v.is_object() { serde_json::from_value::<ToolPolicy>(v).map_err(|e| e.to_string()) } else { Err("not an object".to_string()) };
    match parsed {
        Ok(p) => normalize_tools(Some(p)),
        Err(e) => {
            tracing::error!(capability, error = %e, "capability_manifest.tools is malformed; the capability allows no tool until it is re-registered");
            Some(ToolPolicy { allow: Some(Vec::new()), ..ToolPolicy::default() })
        }
    }
}

/// Reads `capability_manifest.tool_timeouts` leniently (docs/specs/2026-12-24-v2-long-running-tools.md LT2). A non-object is empty;
/// an entry whose key is not `^[A-Za-z0-9_-]{1,64}$` or whose value is not an integer in `1..=3600` is skipped with a WARN naming the
/// capability. A damaged value can only fall back to the default timeout, so leniency is safe.
pub fn tool_timeouts_from_db(capability: &str, v: &serde_json::Value) -> std::collections::BTreeMap<String, u32> {
    let Some(map) = v.as_object() else {
        tracing::warn!(capability, "capability_manifest.tool_timeouts is not an object; ignored");
        return Default::default();
    };
    let mut out = std::collections::BTreeMap::new();
    for (key, value) in map {
        let key_ok = (1..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let secs = value.as_u64().filter(|n| (1..=3600).contains(n));
        match (key_ok, secs) {
            (true, Some(n)) => {
                out.insert(key.clone(), n as u32);
            }
            _ => tracing::warn!(capability, tool = %key, "capability_manifest.tool_timeouts entry is invalid; ignored"),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapabilityManifest {
    pub name: String,
    pub image: String,
    pub endpoint: String,
    #[serde(default)]
    pub credentials: Vec<String>,
    /// Operator `per_user` service template names this capability spends PER USER (forgejo #118). Names are validated at
    /// the admin route; they are resolved (and refused) per call, never at registration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_credentials: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    /// Per-hook budget and MIME filter (forgejo #122 #123), keyed by hook name in either spelling. Omitted from GET when
    /// empty. Validated at the admin route; read leniently everywhere else (`crate::hook_config`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hook_config: std::collections::BTreeMap<String, crate::hook_config::HookConfig>,
    /// Own tool names (or `"*"`) whose calls need the user's /approve (3.2). Always serialized.
    #[serde(default)]
    pub approval_tools: Vec<String>,
    /// Own tool names (or `"*"`) whose calls may run concurrently with other opted-in calls of one model reply
    /// (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.3). Always serialized.
    #[serde(default)]
    pub parallel_tools: Vec<String>,
    /// Route this capability's MCP traffic through the broker (docs/specs/2026-11-09-v2-capability-upstream.md). Omitted from GET when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<Upstream>,
    /// Tool-surface control: allow-list, digest pins, description overrides (docs/specs/2026-11-09-v2-capability-tools.md). Omitted from GET when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolPolicy>,
    #[serde(default)]
    pub uses: Uses,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_claims: Option<IdentityClaimsDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadDecl>,
    /// Per-tool `tools/call` timeout in seconds, keyed by raw tool name (docs/specs/2026-12-24-v2-long-running-tools.md LT1, LT2).
    /// Omitted from GET when empty. Validated at the admin route; read leniently everywhere else (`tool_timeouts_from_db`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub tool_timeouts: std::collections::BTreeMap<String, u32>,
}

/// Where an externally-deployed capability runs (G6a): the namespace and ServiceAccount whose projected token the
/// gateway's exchange route maps to this capability. Both are Kubernetes names (DNS-1123 label / subdomain), so the
/// TokenReview username `system:serviceaccount:<ns>:<sa>` parses unambiguously.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadDecl {
    pub namespace: String,
    pub service_account: String,
}

fn is_dns_label(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// DNS-1123 label, at most 63 bytes: the schema pattern and the migration CHECK, as code.
pub fn valid_workload_namespace(s: &str) -> bool {
    s.len() <= 63 && is_dns_label(s)
}

/// DNS-1123 subdomain, at most 253 bytes: dot-separated labels (no per-label cap, exactly as the schema pattern).
pub fn valid_workload_service_account(s: &str) -> bool {
    s.len() <= 253 && s.split('.').all(is_dns_label)
}

/// The epoch bump rule (SD6): whenever the stored pair CHANGES in any way (absent->set, set->other, set->absent).
pub fn workload_change_requires_epoch_bump(
    old: Option<&WorkloadDecl>,
    new: Option<&WorkloadDecl>,
) -> bool {
    old != new
}

/// A `put_capability` hit the unique `(workload_namespace, workload_service_account)` index: another capability
/// already declares the pair. The transaction rolled back; nothing was written.
#[derive(Debug)]
pub struct WorkloadTaken;

impl std::fmt::Display for WorkloadTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "workload (namespace, service_account) is already declared by another capability"
        )
    }
}

impl std::error::Error for WorkloadTaken {}

fn map_workload_taken(e: sqlx::Error) -> anyhow::Error {
    if let sqlx::Error::Database(db) = &e {
        if db.code().as_deref() == Some("23505")
            && db.constraint() == Some("capability_manifest_workload_idx")
        {
            return WorkloadTaken.into();
        }
    }
    e.into()
}

/// `credentials, user_credentials, identity_claims, workload_namespace, workload_service_account, hook_config, hooks` of the row
/// `put_capability` replaces.
type ExistingCapability = (
    Vec<String>,
    Vec<String>,
    Option<serde_json::Value>,
    Option<String>,
    Option<String>,
    serde_json::Value,
    Vec<String>,
);

fn workload_from_columns(ns: Option<String>, sa: Option<String>) -> Option<WorkloadDecl> {
    match (ns, sa) {
        (Some(namespace), Some(service_account)) => Some(WorkloadDecl {
            namespace,
            service_account,
        }),
        _ => None, // the both-or-neither CHECK makes a half pair unrepresentable
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChannelManifest {
    #[serde(rename = "type")]
    pub type_: String,
    /// Informational and optional (migration 0040): nothing spawns a
    /// channel image. The digest-pin shape is still checked when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub credential_mode: String,
    pub verification: String,
    /// Informational and optional (migration 0040): the adapter's
    /// `Register` frame is authoritative for the runtime feature set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<serde_json::Value>,
    #[serde(default)]
    pub allowed_entries: Vec<String>,
    /// New, nullable (risk 97 gap-closure): the signed_webhook vendor
    /// shape. `None` for every none/oidc_jwt/matrix_event row -- the DB
    /// CHECK (migration 0024) enforces it is `Some` iff `verification ==
    /// "signed_webhook"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_config: Option<serde_json::Value>,
}

/// The outcome of a `put_*` upsert: whether the row was freshly created, or
/// an existing one was replaced -- and if replaced, the credential set it
/// had BEFORE this write (R2: an update logs old and new credential sets
/// whenever they differ; this module supplies the "old" half, which is
/// otherwise unrecoverable once the row is overwritten).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    Updated {
        old_credentials: Vec<String>,
        old_identity_claims: Option<IdentityClaimsDecl>,
        /// Capability puts only; `put_tool` reports empty.
        old_user_credentials: Vec<String>,
        /// Capability puts only (`put_tool` reports empty): the stored `hook_config`, read leniently, so the route can
        /// log a widening of `include_text`.
        old_hook_config: std::collections::BTreeMap<String, crate::hook_config::HookConfig>,
        /// Capability puts only: whether any manifest column differs from the stored row; `put_tool` always reports
        /// `true` (tools have no health and never read it).
        manifest_changed: bool,
    },
}

/// The outcome of `put_channel`: like `PutOutcome`, but carries the OLD
/// `credential_mode`/`verification` on an update rather than a credential
/// set -- `channel_manifest` has no `credentials` column, but a change to
/// either of these two DOES take effect for every existing
/// `channel_instance` of this type on the very next turn (R2's "an update
/// logs old and new" applies here just as much as to a credential set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelPutOutcome {
    Created,
    Updated {
        old_credential_mode: String,
        old_verification: String,
    },
}

/// A `delete_channel` was refused because a `channel_instance` row still
/// references this type via its FK. The row was NOT deleted.
#[derive(Debug)]
pub struct InUse(pub String);

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is still referenced by a channel_instance", self.0)
    }
}

impl std::error::Error for InUse {}

// ---------- tool_manifest ----------

pub async fn put_tool(pool: &PgPool, m: &ToolManifest) -> anyhow::Result<PutOutcome> {
    put_tool_guarded(pool, m, true, &[]).await.map_err(|e| match e {
        PutToolError::Db(e) => e,
        other => anyhow::anyhow!("{other}"),
    })
}

/// Why `put_tool_guarded` refused or failed.
#[derive(Debug)]
pub enum PutToolError {
    /// The manifest names these volume classes, the stored pre-image did not, and the caller may not add classes (`admin:volumes`).
    NeedsVolumesAdmin(Vec<String>),
    /// The manifest names a volume class that is not registered (or was deleted concurrently).
    UnknownVolumeClass(String),
    /// A named class's scope differs from the one the caller resolved (the class was deleted and re-registered meanwhile).
    ScopeChanged(String),
    Db(anyhow::Error),
}

impl std::fmt::Display for PutToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PutToolError::NeedsVolumesAdmin(c) => write!(f, "adding the volume classes {c:?} needs the admin:volumes permission"),
            PutToolError::UnknownVolumeClass(c) => write!(f, "no volume class named {c:?}"),
            PutToolError::ScopeChanged(c) => write!(f, "the volume class {c:?} changed while the manifest was checked; retry"),
            PutToolError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for PutToolError {}

impl From<sqlx::Error> for PutToolError {
    fn from(e: sqlx::Error) -> Self {
        PutToolError::Db(e.into())
    }
}

/// `put_tool` with the volume rules of docs/specs/2026-11-26-v2-managed-volumes.md V4, enforced inside the locked transaction (the
/// advisory lock on the tool name is taken before the pre-image read, so the comparison cannot race another put of the same tool):
/// unless `may_add_volume_classes` (the caller holds `admin:volumes`), any change to the declared volumes other than removing entries is
/// refused (`volume::widened_classes`: a new class, a changed path, `read_only` flipped to writable). Every named class is locked FOR
/// SHARE in the same transaction, so a concurrent `volume::delete_class` (FOR UPDATE) either sees this manifest or makes this put fail
/// with `UnknownVolumeClass`; `resolved_scopes` (`(class, scope)` as the route validated against, empty = unchecked) must still match,
/// else `ScopeChanged`.
pub async fn put_tool_guarded(
    pool: &PgPool,
    m: &ToolManifest,
    may_add_volume_classes: bool,
    resolved_scopes: &[(String, String)],
) -> Result<PutOutcome, PutToolError> {
    let mut tx = pool.begin().await?;
    // Transaction-scoped advisory lock, keyed on kind + name, taken BEFORE
    // the read below: under READ COMMITTED, two concurrent put_tool calls
    // for the same name could otherwise both read the same stale
    // pre-image (the audit log then misses a credential change) or both
    // read no row at all and both report Created. Serialising writers on
    // this name closes both races; auto-released on commit/rollback, no
    // explicit unlock needed. Distinct prefix per kind so a tool and a
    // capability that happen to share a name don't serialise against each
    // other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("tool:{}", m.name))
        .execute(&mut *tx)
        .await?;
    let existing: Option<(Vec<String>, Option<serde_json::Value>, Option<serde_json::Value>)> =
        sqlx::query_as("SELECT credentials, identity_claims, volumes FROM tool_manifest WHERE name = $1")
            .bind(&m.name)
            .fetch_optional(&mut *tx)
            .await?;
    let classes = crate::volume::declared_classes(&m.volumes);
    if !classes.is_empty() {
        let old = crate::volume::old_decls(existing.as_ref().and_then(|e| e.2.as_ref()));
        let widened = crate::volume::widened_classes(&old, &m.volumes);
        if !may_add_volume_classes && !widened.is_empty() {
            return Err(PutToolError::NeedsVolumesAdmin(widened));
        }
        let locked = crate::volume::lock_classes_shared(&mut tx, &classes).await.map_err(|e| match e {
            crate::volume::LockError::Unknown(c) => PutToolError::UnknownVolumeClass(c),
            crate::volume::LockError::Db(e) => PutToolError::Db(e),
        })?;
        if let Some((c, _)) = resolved_scopes.iter().find(|r| !locked.contains(r)) {
            return Err(PutToolError::ScopeChanged(c.clone()));
        }
    }
    let volumes_json = crate::volume::decls_to_json(&m.volumes).map_err(PutToolError::Db)?;
    let existing = existing.map(|(a, b, _)| (a, b));
    sqlx::query(
        "INSERT INTO tool_manifest
            (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, background_deadline_seconds, user_services, requires_approval, scratch_mib, run_as_uid, run_as_gid, shm_mib, background_reporting, parallel_safe, exec, volumes, network)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, description = EXCLUDED.description,
            args_json_schema = EXCLUDED.args_json_schema, credentials = EXCLUDED.credentials,
            resources = EXCLUDED.resources, timeout_seconds = EXCLUDED.timeout_seconds,
            needs_workspace = EXCLUDED.needs_workspace, uses = EXCLUDED.uses,
            identity_claims = EXCLUDED.identity_claims,
            background_deadline_seconds = EXCLUDED.background_deadline_seconds,
            user_services = EXCLUDED.user_services, requires_approval = EXCLUDED.requires_approval,
            scratch_mib = EXCLUDED.scratch_mib, run_as_uid = EXCLUDED.run_as_uid,
            run_as_gid = EXCLUDED.run_as_gid, shm_mib = EXCLUDED.shm_mib,
            background_reporting = EXCLUDED.background_reporting, parallel_safe = EXCLUDED.parallel_safe,
            exec = EXCLUDED.exec, volumes = EXCLUDED.volumes, network = EXCLUDED.network",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.description)
    .bind(&m.args_json_schema)
    .bind(&m.credentials)
    .bind(&m.resources)
    .bind(m.timeout_seconds)
    .bind(m.needs_workspace)
    .bind(serde_json::to_value(&m.uses).map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.identity_claims.as_ref().map(serde_json::to_value).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.background.map(|b| i32::try_from(b.deadline_seconds)).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.user_services)
    .bind(m.requires_approval)
    .bind(m.scratch_mib.map(i32::try_from).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.run_as.map(|r| i32::try_from(r.uid)).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.run_as.map(|r| i32::try_from(r.gid)).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.shm_mib.map(i32::try_from).transpose().map_err(|e| PutToolError::Db(e.into()))?)
    .bind(m.background.map(|b| b.reporting).unwrap_or(false))
    .bind(m.parallel_safe)
    .bind(&m.exec)
    .bind(&volumes_json)
    .bind(m.network.map(ToolNetwork::as_str))
    .execute(&mut *tx)
    .await?;
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit().await?;
    Ok(match existing {
        Some((old_credentials, old_claims)) => PutOutcome::Updated {
            old_credentials,
            old_identity_claims: identity_claims_from_db("tool", &m.name, old_claims),
            old_user_credentials: Vec::new(),
            old_hook_config: Default::default(),
            manifest_changed: true,
        },
        None => PutOutcome::Created,
    })
}

/// One `tool_manifest` row as `TOOL_COLUMNS` selects it. A struct, not a tuple: the columns are past sqlx's 16-tuple limit.
#[derive(sqlx::FromRow)]
struct ToolRow {
    name: String,
    image: String,
    description: String,
    args_json_schema: serde_json::Value,
    credentials: Vec<String>,
    resources: serde_json::Value,
    timeout_seconds: i32,
    needs_workspace: bool,
    uses: serde_json::Value,
    identity_claims: Option<serde_json::Value>,
    background: Option<serde_json::Value>,
    user_services: bool,
    gates: serde_json::Value,
    scratch_mib: Option<i32>,
    run_as: Option<serde_json::Value>,
    shm_mib: Option<i32>,
    exec: Option<serde_json::Value>,
    volumes: Option<serde_json::Value>,
    network: Option<String>,
}

fn tool_from_row(row: ToolRow) -> ToolManifest {
    let ToolRow {
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
        uses,
        identity_claims,
        background,
        user_services,
        gates,
        scratch_mib,
        run_as,
        shm_mib,
        exec,
        volumes,
        network,
    } = row;
    let name_for_volumes = name.clone();
    let (requires_approval, parallel_safe) = tool_gates_from_db(&name, gates);
    let uses = uses_from_db("tool", &name, uses);
    let identity_claims = identity_claims_from_db("tool", &name, identity_claims);
    let background = background_from_db(&name, background);
    // The table CHECK keeps this in 1..=65536; a value that is not (a hand edit) is loud, never silently the default.
    let scratch_mib = scratch_mib.and_then(|n| match u32::try_from(n) {
        Ok(v) => Some(v),
        Err(_) => {
            tracing::warn!(tool = ?name, value = n, "a tool row carries an out-of-range scratch_mib; ignoring it");
            None
        }
    });
    let run_as = run_as_from_db(&name, run_as);
    // The table CHECK keeps shm_mib in 1..=65536; a value that is not (a hand edit) is loud, never silently a size.
    let shm_mib = shm_mib.and_then(|n| match u32::try_from(n) {
        Ok(v) if v >= 1 => Some(v),
        _ => {
            tracing::warn!(tool = ?name, value = n, "a tool row carries an out-of-range shm_mib; ignoring it");
            None
        }
    });
    ToolManifest {
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
        uses,
        identity_claims,
        background,
        user_services,
        requires_approval,
        parallel_safe,
        scratch_mib,
        run_as,
        shm_mib,
        exec,
        volumes: crate::volume::decls_from_db("tool", &name_for_volumes, volumes),
        network: tool_network_from_db(&name_for_volumes, network.as_deref()),
    }
}

/// The folded `requires_approval` / `parallel_safe` column (`{"requires_approval": bool, "parallel_safe": bool}`; see `TOOL_COLUMNS`).
/// Each member is read on its own and fails safe: a missing or malformed `requires_approval` reads `true` (gated), a missing or
/// malformed `parallel_safe` reads `false` (serial), a valid member keeps its value, and a value that is not an object reads
/// `(true, false)`. Each fallback logs a WARN naming the tool. The SQL builds the object from NOT NULL columns, so this guards a hand
/// edit only. One copy: the coordinator's own tool reader calls it on the parsed text.
pub fn tool_gates_from_db(tool: &str, value: serde_json::Value) -> (bool, bool) {
    let serde_json::Value::Object(o) = value else {
        tracing::warn!(tool = ?tool, "a tool row carries a malformed gates value; reading it as approval-gated and not parallel");
        return (true, false);
    };
    let requires_approval = match o.get("requires_approval").and_then(serde_json::Value::as_bool) {
        Some(b) => b,
        None => {
            tracing::warn!(tool = ?tool, "a tool row carries a missing or malformed requires_approval; reading it as true");
            true
        }
    };
    let parallel_safe = match o.get("parallel_safe").and_then(serde_json::Value::as_bool) {
        Some(b) => b,
        None => {
            tracing::warn!(tool = ?tool, "a tool row carries a missing or malformed parallel_safe; reading it as false");
            false
        }
    };
    (requires_approval, parallel_safe)
}

// run_as_uid and run_as_gid are folded into one jsonb value, as are the background pair and the two boolean gates
// (requires_approval, parallel_safe) to keep the select list short.
const TOOL_COLUMNS: &str =
    "name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, \
     CASE WHEN background_deadline_seconds IS NULL THEN NULL ELSE jsonb_build_object('deadline_seconds', background_deadline_seconds, 'reporting', background_reporting) END AS background, user_services, \
     jsonb_build_object('requires_approval', requires_approval, 'parallel_safe', parallel_safe) AS gates, scratch_mib, \
     CASE WHEN run_as_uid IS NULL THEN NULL ELSE jsonb_build_object('uid', run_as_uid, 'gid', run_as_gid) END AS run_as, shm_mib, exec, volumes, network";

pub async fn get_tool(pool: &PgPool, name: &str) -> anyhow::Result<Option<ToolManifest>> {
    let row: Option<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(tool_from_row))
}

pub async fn list_tools(pool: &PgPool) -> anyhow::Result<Vec<ToolManifest>> {
    let rows: Vec<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(tool_from_row).collect())
}

/// Tools are referenced only by allow-only grant strings (`tool:<name>`),
/// never by a foreign key -- a dangling grant grants nothing, so this
/// delete is always safe and never returns `InUse`.
pub async fn delete_tool(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let res = sqlx::query("DELETE FROM tool_manifest WHERE name = $1")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 1 {
        crate::registry_generation::bump(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(res.rows_affected() == 1)
}

// ---------- capability_manifest ----------

/// Library entry point with no principal. It is NOT a place to enforce the `admin:roles` rule for a capability that holds a mandatory
/// (`hook_config.<guard>.scope: "all"`) hook (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.2, 4.3): that rule lives in the
/// admin routes (`put_capability_route`, `delete_capability_route`), the only production callers. A new caller must route through them.
pub async fn put_capability(pool: &PgPool, m: &CapabilityManifest) -> anyhow::Result<PutOutcome> {
    put_capability_with_principal(pool, m)
        .await
        .map(|(outcome, _)| outcome)
}

/// `put_capability`, also returning the id of the capability's `svc:<name>` principal when the manifest declares a
/// `workload` (created or found in the same transaction), else `None`. A manifest without a `workload` never touches
/// the principal, so its name shape is not checked against the service-principal grammar.
pub async fn put_capability_with_principal(
    pool: &PgPool,
    m: &CapabilityManifest,
) -> anyhow::Result<(PutOutcome, Option<uuid::Uuid>)> {
    let mut tx = pool.begin().await?;
    // See put_tool's identical lock for why -- same create/update races, same fix, distinct key prefix so tool and
    // capability names never serialise against each other. It serialises two puts of the SAME name only; two
    // DIFFERENT names racing for one pair are serialised by the unique index (mapped to `WorkloadTaken` below).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("capability:{}", m.name))
        .execute(&mut *tx)
        .await?;
    let tools = normalize_tools(m.tools.clone());
    let existing: Option<ExistingCapability> = sqlx::query_as(
        "SELECT credentials, user_credentials, identity_claims, workload_namespace, workload_service_account, hook_config, hooks \
         FROM capability_manifest WHERE name = $1",
    )
    .bind(&m.name)
    .fetch_optional(&mut *tx)
    .await?;
    let old_workload = existing
        .as_ref()
        .and_then(|(_, _, _, ns, sa, _, _)| workload_from_columns(ns.clone(), sa.clone()));
    // `tool_timeouts` is deliberately NOT compared: a timeout change must not reset the capability's health.
    // G6c SD12: did the manifest CHANGE? A SQL row comparison inside the transaction (under the advisory lock), so an
    // identical helm re-apply does NOT reset health. Casts keep the parameter types unambiguous.
    let changed: bool = if existing.is_some() {
        sqlx::query_scalar(
            "SELECT (image, endpoint, credentials, user_credentials, hooks, uses, identity_claims, workload_namespace, workload_service_account, hook_config, approval_tools, parallel_tools, upstream, tools) \
             IS DISTINCT FROM ($2::text, $3::text, $4::text[], $5::text[], $6::text[], $7::jsonb, $8::jsonb, $9::text, $10::text, $11::jsonb, $12::jsonb, $13::jsonb, $14::jsonb, $15::jsonb) \
             FROM capability_manifest WHERE name = $1",
        )
        .bind(&m.name)
        .bind(&m.image)
        .bind(&m.endpoint)
        .bind(&m.credentials)
        .bind(&m.user_credentials)
        .bind(&m.hooks)
        .bind(serde_json::to_value(&m.uses)?)
        .bind(m.identity_claims.as_ref().map(serde_json::to_value).transpose()?)
        .bind(m.workload.as_ref().map(|w| w.namespace.as_str()))
        .bind(m.workload.as_ref().map(|w| w.service_account.as_str()))
        .bind(serde_json::to_value(&m.hook_config)?)
        .bind(serde_json::json!(m.approval_tools))
        .bind(serde_json::json!(m.parallel_tools))
        .bind(m.upstream.as_ref().map(serde_json::to_value).transpose()?)
        .bind(tools.as_ref().map(serde_json::to_value).transpose()?)
        .fetch_one(&mut *tx)
        .await?
    } else {
        false
    };
    let upserted = sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, user_credentials, hooks, uses, identity_claims, workload_namespace, workload_service_account, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, endpoint = EXCLUDED.endpoint,
            credentials = EXCLUDED.credentials, user_credentials = EXCLUDED.user_credentials, hooks = EXCLUDED.hooks,
            uses = EXCLUDED.uses, identity_claims = EXCLUDED.identity_claims,
            workload_namespace = EXCLUDED.workload_namespace,
            workload_service_account = EXCLUDED.workload_service_account,
            hook_config = EXCLUDED.hook_config, approval_tools = EXCLUDED.approval_tools,
            parallel_tools = EXCLUDED.parallel_tools, upstream = EXCLUDED.upstream, tools = EXCLUDED.tools, tool_timeouts = EXCLUDED.tool_timeouts",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.endpoint)
    .bind(&m.credentials)
    .bind(&m.user_credentials)
    .bind(&m.hooks)
    .bind(serde_json::to_value(&m.uses)?)
    .bind(m.identity_claims.as_ref().map(serde_json::to_value).transpose()?)
    .bind(m.workload.as_ref().map(|w| w.namespace.as_str()))
    .bind(m.workload.as_ref().map(|w| w.service_account.as_str()))
    .bind(serde_json::to_value(&m.hook_config)?)
    .bind(serde_json::json!(m.approval_tools))
    .bind(serde_json::json!(m.parallel_tools))
    .bind(m.upstream.as_ref().map(serde_json::to_value).transpose()?)
    .bind(tools.as_ref().map(serde_json::to_value).transpose()?)
    .bind(serde_json::to_value(&m.tool_timeouts)?)
    .execute(&mut *tx)
    .await;
    if let Err(e) = upserted {
        return Err(map_workload_taken(e)); // the open transaction rolls back on drop
    }
    if changed {
        // The health of the OLD registration says nothing about the new one; a missing row IS `unknown`.
        sqlx::query("DELETE FROM capability_health WHERE name = $1")
            .bind(&m.name)
            .execute(&mut *tx)
            .await?;
    }
    let bump = workload_change_requires_epoch_bump(old_workload.as_ref(), m.workload.as_ref());
    // Only a workload-bearing put (or one that removes/changes a workload) touches the principal; legacy puts are
    // unaffected by the name shape.
    let username = if bump || m.workload.is_some() {
        Some(crate::identity::service_username(&m.name)?)
    } else {
        None
    };
    if let (true, Some(username)) = (bump, &username) {
        // Same SQL as `rotate_service_token_epoch`; a no-op when no principal exists yet.
        sqlx::query(
            r#"UPDATE "user" SET token_epoch = token_epoch + 1 WHERE username = $1 AND kind = 'service'"#,
        )
        .bind(username)
        .execute(&mut *tx)
        .await?;
    }
    let mut principal = None;
    if let (Some(_), Some(username)) = (&m.workload, &username) {
        // Exactly `create_service_principal`'s insert, so a crash cannot leave a workload manifest without its
        // principal. An existing principal (even a disabled one, SD8) is left alone.
        sqlx::query(
            r#"INSERT INTO "user" (username, status, kind) VALUES ($1, 'active', 'service')
               ON CONFLICT (username) DO NOTHING"#,
        )
        .bind(username)
        .execute(&mut *tx)
        .await?;
        principal = Some(
            sqlx::query_scalar::<_, uuid::Uuid>(
                r#"SELECT id FROM "user" WHERE username = $1 AND kind = 'service'"#,
            )
            .bind(username)
            .fetch_one(&mut *tx)
            .await?,
        );
    }
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit().await?;
    let outcome = match existing {
        Some((old_credentials, old_user_credentials, old_claims, _, _, old_hook_config, old_hooks)) => {
            PutOutcome::Updated {
                old_credentials,
                old_identity_claims: identity_claims_from_db("capability", &m.name, old_claims),
                old_user_credentials,
                old_hook_config: crate::hook_config::hook_config_from_db(
                    "capability",
                    &m.name,
                    &old_hooks,
                    old_hook_config,
                ),
                manifest_changed: changed,
            }
        }
        None => PutOutcome::Created,
    };
    Ok((outcome, principal))
}

type CapabilityRow = (
    String,
    String,
    String,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    serde_json::Value,
    Option<serde_json::Value>,
    Option<String>,
    Option<String>,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
    serde_json::Value,
);

fn capability_from_row(row: CapabilityRow) -> CapabilityManifest {
    let (
        name,
        image,
        endpoint,
        credentials,
        user_credentials,
        hooks,
        uses,
        identity_claims,
        workload_namespace,
        workload_service_account,
        hook_config,
        approval_tools,
        parallel_tools,
        upstream,
        tools,
        tool_timeouts,
    ) = row;
    let tool_timeouts = tool_timeouts_from_db(&name, &tool_timeouts);
    let uses = uses_from_db("capability", &name, uses);
    let identity_claims = identity_claims_from_db("capability", &name, identity_claims);
    let hook_config = crate::hook_config::hook_config_from_db("capability", &name, &hooks, hook_config);
    let approval_tools = approval_tools_from_db(&name, approval_tools);
    let parallel_tools = parallel_tools_from_db(&name, parallel_tools);
    let upstream = upstream_from_db(&name, upstream);
    let tools = tools_from_db(&name, tools);
    CapabilityManifest {
        name,
        image,
        endpoint,
        credentials,
        user_credentials,
        hooks,
        hook_config,
        approval_tools,
        parallel_tools,
        upstream,
        tools,
        uses,
        identity_claims,
        workload: workload_from_columns(workload_namespace, workload_service_account),
        tool_timeouts,
    }
}

/// Tolerant read of `capability_manifest.approval_tools` (spec 3.3): a non-array is empty, a non-string member is skipped,
/// each with a WARN naming the capability; never panics.
pub fn approval_tools_from_db(capability: &str, value: serde_json::Value) -> Vec<String> {
    string_list_from_db("approval_tools", capability, value)
}

/// The same tolerant read for `capability_manifest.parallel_tools` (docs/specs/2026-11-08-v2-parallel-tool-calls.md 4.3).
pub fn parallel_tools_from_db(capability: &str, value: serde_json::Value) -> Vec<String> {
    string_list_from_db("parallel_tools", capability, value)
}

fn string_list_from_db(field: &'static str, capability: &str, value: serde_json::Value) -> Vec<String> {
    let serde_json::Value::Array(items) = value else {
        tracing::warn!(capability, field, "{field} is not an array; treating it as empty");
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| match v {
            serde_json::Value::String(s) => Some(s),
            other => {
                tracing::warn!(capability, field, member = %other, "{field} member is not a string; ignored");
                None
            }
        })
        .collect()
}

const CAPABILITY_COLUMNS: &str = "name, image, endpoint, credentials, user_credentials, hooks, uses, identity_claims, workload_namespace, workload_service_account, hook_config, approval_tools, parallel_tools, upstream, tools, tool_timeouts";

/// One `capability_manifest` x `"user"` row of the exchange mapping (spec §7.7). `principal`/`status`/`token_epoch`
/// are `None` when the capability's `svc:<name>` principal does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadMappingRow {
    pub capability: String,
    pub principal: Option<uuid::Uuid>,
    pub status: Option<String>,
    pub token_epoch: Option<i32>,
    /// The manifest's declared `credentials`, as stored (unsorted, possibly with duplicates, possibly over the cap:
    /// stored manifests are never re-validated). Read in the same query as the mapping so there is one live read.
    pub credentials: Vec<String>,
}

/// Row shape of the mapping query (a named alias keeps `clippy::type_complexity` quiet).
type MappingTuple = (
    String,
    Option<uuid::Uuid>,
    Option<String>,
    Option<i32>,
    Vec<String>,
);

/// The capability (and its service principal) declared for a VERIFIED `(namespace, service_account)`. `LIMIT 2`: the
/// unique index makes more than one row impossible, and two rows are the caller's fail-closed `mapping_ambiguous`
/// (an operator dropped the index). Indexed point query; never cached by any caller.
pub async fn workload_mapping(
    pool: &PgPool,
    namespace: &str,
    service_account: &str,
) -> anyhow::Result<Vec<WorkloadMappingRow>> {
    let rows: Vec<MappingTuple> = sqlx::query_as(
        r#"SELECT c.name, u.id, u.status, u.token_epoch, c.credentials
             FROM capability_manifest c
             LEFT JOIN "user" u ON u.username = 'svc:' || c.name AND u.kind = 'service'
            WHERE c.workload_namespace = $1 AND c.workload_service_account = $2
            LIMIT 2"#,
    )
    .bind(namespace)
    .bind(service_account)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(capability, principal, status, token_epoch, credentials)| WorkloadMappingRow {
                capability,
                principal,
                status,
                token_epoch,
                credentials,
            },
        )
        .collect())
}

pub async fn get_capability(
    pool: &PgPool,
    name: &str,
) -> anyhow::Result<Option<CapabilityManifest>> {
    let row: Option<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(capability_from_row))
}

pub async fn list_capabilities(pool: &PgPool) -> anyhow::Result<Vec<CapabilityManifest>> {
    let rows: Vec<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(capability_from_row).collect())
}

/// The longest name in `candidates` that is a registered capability, if any.
pub async fn longest_registered_capability(
    pool: &PgPool,
    candidates: &[String],
) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT name FROM capability_manifest WHERE name = ANY($1) ORDER BY length(name) DESC LIMIT 1",
    )
    .bind(candidates)
    .fetch_optional(pool)
    .await?)
}

/// Same R7 reasoning as `delete_tool`: capabilities are referenced only by
/// allow-only `capability:<name>` grant strings, never by a foreign key.
pub async fn delete_capability(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let res = sqlx::query("DELETE FROM capability_manifest WHERE name = $1")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 1 {
        crate::registry_generation::bump(&mut tx).await?;
    }
    // Grants are keyed by name with no foreign key: they go whether or not a manifest row existed, so a re-registered name starts with none.
    crate::notice_grant::delete_for_capability(&mut tx, name).await?;
    tx.commit().await?;
    Ok(res.rows_affected() == 1)
}

// ---------- channel_manifest ----------

pub async fn put_channel(pool: &PgPool, m: &ChannelManifest) -> anyhow::Result<ChannelPutOutcome> {
    let mut tx = pool.begin().await?;
    // See put_tool's identical lock for why -- same create/update races,
    // same fix, distinct key prefix so a channel type never serialises
    // against a tool/capability name.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel:{}", m.type_))
        .execute(&mut *tx)
        .await?;
    // channel_manifest carries no `credentials` column (0003_registry.sql),
    // but `credential_mode`/`verification` are exactly as load-bearing: a
    // change to either takes effect for every existing `channel_instance`
    // of this type on the very next turn, so the OLD values are read here,
    // under the lock, in the same transaction -- otherwise unrecoverable
    // once the row is overwritten.
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT credential_mode, verification FROM channel_manifest WHERE type = $1",
    )
    .bind(&m.type_)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries, verification_config)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (type) DO UPDATE SET
            image = EXCLUDED.image, credential_mode = EXCLUDED.credential_mode,
            verification = EXCLUDED.verification, features = EXCLUDED.features,
            allowed_entries = EXCLUDED.allowed_entries,
            verification_config = EXCLUDED.verification_config",
    )
    .bind(&m.type_)
    .bind(&m.image)
    .bind(&m.credential_mode)
    .bind(&m.verification)
    .bind(&m.features)
    .bind(&m.allowed_entries)
    .bind(&m.verification_config)
    .execute(&mut *tx)
    .await?;
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit().await?;
    Ok(match existing {
        Some((old_credential_mode, old_verification)) => ChannelPutOutcome::Updated {
            old_credential_mode,
            old_verification,
        },
        None => ChannelPutOutcome::Created,
    })
}

/// The channel type of the external agent-run API's system channel (docs/specs/2026-12-02-v2-agent-run-api.md section 6).
pub const API_CHANNEL_TYPE: &str = "api";
/// The id of the system channel instance every API run is anchored to.
pub const API_CHANNEL_INSTANCE: &str = "kubeclaw-api";

/// What [`ensure_api_channel`] created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnsureOutcome {
    pub manifest_created: bool,
    pub instance_created: bool,
}

/// Creates the `api` channel manifest and the `kubeclaw-api` instance when absent, never overwriting an existing row. One transaction
/// under the advisory locks `put_channel` (`channel:api`) and `put_channel_instance` (`channel_instance:kubeclaw-api`) take, in that
/// order. The instance's `credential_ref` is the hash of a random credential that is dropped here: no adapter can attach. After the
/// inserts: an existing `kubeclaw-api` of another type is an error naming it; a manifest `api` whose `verification` is not `none`, or
/// another instance of type `api`, is logged at WARN and left alone.
pub async fn ensure_api_channel(pool: &PgPool) -> anyhow::Result<EnsureOutcome> {
    let mut tx = pool.begin().await?;
    for key in [format!("channel:{API_CHANNEL_TYPE}"), format!("channel_instance:{API_CHANNEL_INSTANCE}")] {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))").bind(key).execute(&mut *tx).await?;
    }
    let manifest_created = sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries, verification_config) \
         VALUES ($1, NULL, 'local', 'none', NULL, '{}', NULL) ON CONFLICT (type) DO NOTHING",
    )
    .bind(API_CHANNEL_TYPE)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let instance_created = sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3) ON CONFLICT (id) DO NOTHING",
    )
    .bind(API_CHANNEL_INSTANCE)
    .bind(API_CHANNEL_TYPE)
    .bind(hash_credential(&generate_credential()))
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let instance_type: String = sqlx::query_scalar("SELECT type FROM channel_instance WHERE id = $1")
        .bind(API_CHANNEL_INSTANCE)
        .fetch_one(&mut *tx)
        .await?;
    if instance_type != API_CHANNEL_TYPE {
        anyhow::bail!(
            "channel instance {API_CHANNEL_INSTANCE} exists with type {instance_type}; it is reserved for the agent-run API (type {API_CHANNEL_TYPE})"
        );
    }
    let verification: String = sqlx::query_scalar("SELECT verification FROM channel_manifest WHERE type = $1")
        .bind(API_CHANNEL_TYPE)
        .fetch_one(&mut *tx)
        .await?;
    if verification != "none" {
        tracing::warn!(verification, "channel manifest {API_CHANNEL_TYPE} has verification other than none (operator-created before the reservation); left as is");
    }
    let others: Vec<String> = sqlx::query_scalar("SELECT id FROM channel_instance WHERE type = $1 AND id <> $2 ORDER BY id")
        .bind(API_CHANNEL_TYPE)
        .bind(API_CHANNEL_INSTANCE)
        .fetch_all(&mut *tx)
        .await?;
    if !others.is_empty() {
        tracing::warn!(instances = ?others, "other channel instances of type {API_CHANNEL_TYPE} exist (operator-created before the reservation); left as is");
    }
    if manifest_created || instance_created {
        crate::registry_generation::bump(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(EnsureOutcome { manifest_created, instance_created })
}

type ChannelRow = (
    String,
    Option<String>,
    String,
    String,
    Option<serde_json::Value>,
    Vec<String>,
    Option<serde_json::Value>,
);

fn channel_from_row(row: ChannelRow) -> ChannelManifest {
    let (
        type_,
        image,
        credential_mode,
        verification,
        features,
        allowed_entries,
        verification_config,
    ) = row;
    ChannelManifest {
        type_,
        image,
        credential_mode,
        verification,
        features,
        allowed_entries,
        verification_config,
    }
}

const CHANNEL_COLUMNS: &str =
    "type, image, credential_mode, verification, features, allowed_entries, verification_config";

pub async fn get_channel(pool: &PgPool, type_: &str) -> anyhow::Result<Option<ChannelManifest>> {
    let row: Option<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest WHERE type = $1"
    ))
    .bind(type_)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(channel_from_row))
}

pub async fn list_channels(pool: &PgPool) -> anyhow::Result<Vec<ChannelManifest>> {
    let rows: Vec<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest ORDER BY type"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(channel_from_row).collect())
}

/// R7: `channel_instance.type` is a foreign key to `channel_manifest.type`
/// with no cascade (0003_registry.sql). A still-referenced channel manifest
/// must not be deletable -- the FK violation (SQLSTATE 23503) is caught and
/// mapped to `InUse`, and the row survives (the failed statement's effects
/// are simply never applied; no explicit rollback needed for a single
/// auto-committed statement).
pub async fn delete_channel(pool: &PgPool, type_: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("DELETE FROM channel_manifest WHERE type = $1")
        .bind(type_)
        .execute(&mut *tx)
        .await;
    match result {
        Ok(res) => {
            if res.rows_affected() == 1 {
                crate::registry_generation::bump(&mut tx).await?;
            }
            tx.commit().await?;
            Ok(res.rows_affected() == 1)
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23503") => {
            Err(InUse(type_.to_string()).into())
        }
        Err(e) => Err(e.into()),
    }
}

// ---------- channel_instance (registry cycle 2, A4/A17) ----------

use sha2::{Digest, Sha256};

/// The ONE hashing function every credential-bearing call site uses: this
/// module's mint/rotate below, and
/// `crate::channel::auth::verify_channel_credential`'s hash-compare in the
/// coordinator crate (Task 5), and `seed-e2e-fixture` (Task 6). Two
/// independent implementations of "how a credential becomes a digest"
/// would be a silent way for the two to drift.
pub fn hash_credential(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

/// High-entropy, machine-generated bearer credential -- the identical
/// construction `SessionStore::issue` (crates/coordinator/src/admin/
/// mod.rs) and the pre-cycle-2 `seed-e2e-fixture` already use for a
/// bearer secret: two concatenated v4 UUIDs in their `.simple()` (no
/// dashes) hex form is 64 lowercase hex characters of randomness with no
/// new dependency. Never stored directly -- always through
/// `hash_credential` first.
fn generate_credential() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChannelInstance {
    pub id: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub config: serde_json::Value,
    /// Optional per-instance override of the install-wide unverified /
    /// attested ceiling role (migration 0041); `None` falls back to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ceiling_role: Option<String>,
    /// New, nullable: the per-install signing secret (a broker `Verify`
    /// catalog entry id) and expected namespace value. Both `None` for
    /// every non-signed_webhook instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_credential: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_namespace: Option<String>,
    /// Optional `{issuer, audience, jwks_url}` override for `oidc_jwt`
    /// verification on this instance; `None` uses the install-wide verifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oidc: Option<serde_json::Value>,
    /// Operator system prompt for this instance's turns (migration 0050);
    /// `None` = none set (the deployment default, if any, applies).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Group-conversation policy (migration 0069); always serialized.
    pub group_policy: crate::GroupPolicy,
    /// Output caps (migration 0085) with every default applied; always serialized.
    pub output: crate::OutputSettings,
    /// Conversation retention override in days (migration 0094): `None` = the deployment default, `0` = keep, `1..=3650` = idle days
    /// after which conversations are erased (docs/specs/2026-12-01-v2-data-governance.md 6.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_retention_days: Option<i32>,
}

/// Manual `Debug`: `system_prompt` prints as its byte length, never its content.
impl std::fmt::Debug for ChannelInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prompt = self.system_prompt.as_ref().map(|p| format!("<{} bytes>", p.len()));
        f.debug_struct("ChannelInstance")
            .field("id", &self.id)
            .field("type_", &self.type_)
            .field("config", &self.config)
            .field("ceiling_role", &self.ceiling_role)
            .field("verification_credential", &self.verification_credential)
            .field("verification_namespace", &self.verification_namespace)
            .field("oidc", &self.oidc)
            .field("system_prompt", &prompt)
            .field("group_policy", &self.group_policy)
            .field("output", &self.output)
            .field("conversation_retention_days", &self.conversation_retention_days)
            .finish()
    }
}

/// The outcome of `put_channel_instance` (A4): a fresh instance gets a
/// freshly minted credential, returned exactly once, here. An update to an
/// existing instance's `config` never mints, returns, or changes a
/// credential -- only `rotate_channel_instance_credential` does that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelInstancePutOutcome {
    Created {
        credential: String,
        /// Group memberships removed in the same transaction because of the instance's `oidc` override (see
        /// [`put_channel_instance_expecting`]).
        purged_group_memberships: u64,
    },
    Updated {
        previous_group_policy: crate::GroupPolicy,
        previous_output: crate::OutputSettings,
        /// The stored `conversation_retention_days` before this PUT (`None` = NULL).
        previous_conversation_retention_days: Option<i32>,
        /// The stored `oidc` override before this PUT (`None` = none).
        previous_oidc: Option<serde_json::Value>,
        /// Group memberships removed in the same transaction because of the instance's `oidc` override (see
        /// [`put_channel_instance_expecting`]).
        purged_group_memberships: u64,
    },
}

/// `type, group_policy, output, conversation_retention_days, oidc` of a stored instance, as a PUT reads them under its lock.
type ExistingInstance = (String, String, serde_json::Value, Option<i32>, Option<serde_json::Value>);

/// What the caller believes the instance's stored `oidc` override is when it writes. The admin routes decide whether the roles
/// grant is needed from the stored override they read; the write checks it again under the instance lock, so a concurrent change
/// between the read and the write cannot slip past the guard.
#[derive(Debug, Clone, PartialEq)]
pub enum OidcExpectation {
    /// No expectation (callers that are not guarded by the roles grant).
    Any,
    /// The stored override must equal this (`None` = the instance has none or does not exist).
    Stored(Option<serde_json::Value>),
}

/// The write was refused because the stored `oidc` override is no longer what the caller read ([`OidcExpectation::Stored`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OidcOverrideChanged;

impl std::fmt::Display for OidcOverrideChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the channel instance's oidc override changed since it was read")
    }
}
impl std::error::Error for OidcOverrideChanged {}

impl OidcExpectation {
    fn check(&self, stored: Option<&serde_json::Value>) -> anyhow::Result<()> {
        match self {
            Self::Stored(expected) if expected.as_ref() != stored => Err(OidcOverrideChanged.into()),
            _ => Ok(()),
        }
    }
}

fn override_issuer(oidc: Option<&serde_json::Value>) -> Option<&str> {
    oidc?.get("issuer")?.as_str()
}

/// Removes, inside `tx`, the group memberships an override can no longer vouch for: those sourced from the previous override's
/// issuer when the override is cleared or its issuer changed, and those sourced from the new override's issuer unless it opts in
/// with `groups: true`. Only `oidc:<override issuer>` sources are touched, never the install issuer's or a local one. Returns the
/// number of memberships removed.
async fn purge_override_groups(
    tx: &mut sqlx::PgConnection,
    previous: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
) -> anyhow::Result<u64> {
    let (old_issuer, new_issuer) = (override_issuer(previous), override_issuer(new));
    let mut purged = 0;
    if let Some(old) = old_issuer.filter(|o| Some(*o) != new_issuer) {
        purged += crate::identity::purge_group_source(&mut *tx, &crate::identity::oidc_source(old)).await?;
    }
    let opted_in = new.and_then(|n| n.get("groups")).and_then(serde_json::Value::as_bool) == Some(true);
    if let Some(issuer) = new_issuer.filter(|_| !opted_in) {
        purged += crate::identity::purge_group_source(&mut *tx, &crate::identity::oidc_source(issuer)).await?;
    }
    Ok(purged)
}

/// `put_channel_instance` was refused because `id` already exists under a
/// DIFFERENT `type` (A4: "changing type on update returns 409" -- identities
/// and schedules are keyed to the instance, and silently reassigning its
/// type would strand them against a channel adapter that no longer matches).
#[derive(Debug)]
pub struct TypeChanged {
    pub id: String,
    pub existing_type: String,
    pub attempted_type: String,
}

impl std::fmt::Display for TypeChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "channel_instance {:?} already exists with type {:?}; cannot change it to {:?} via PUT",
            self.id, self.existing_type, self.attempted_type
        )
    }
}
impl std::error::Error for TypeChanged {}

/// `delete_channel_instance` was refused because a `schedule` row still
/// references this instance (A4). Checked via an explicit
/// `SELECT EXISTS(...)`, not a foreign-key violation: migration 0008
/// dropped `schedule.channel_instance_id`'s FK entirely, so there is no FK
/// error for this delete to catch.
#[derive(Debug)]
pub struct ScheduleInUse(pub String);

impl std::fmt::Display for ScheduleInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is still referenced by a schedule", self.0)
    }
}
impl std::error::Error for ScheduleInUse {}

/// Upserts `channel_instance` by id (A4). Locked on `channel_instance:<id>`
/// for the same create/update-race reason `put_tool`'s advisory lock
/// exists -- two concurrent PUTs of a brand-new id must not both decide
/// "Created" and mint two different credentials while only one row
/// survives.
///
/// R-SW4: `verification_credential`/`verification_namespace` are
/// overwritten UNCONDITIONALLY on every call, create or update -- exactly
/// like `config`, a PUT here is a full replace, never a partial patch.
/// Passing `None` for either on an UPDATE always clears whatever secret
/// was stored, even if the previous row had one. This is safe only
/// because the one caller, `channel_instance_routes::put_channel_instance_route`,
/// refuses the request with 400 before ever reaching this function
/// whenever the instance's channel type has `verification ==
/// "signed_webhook"` and either field is absent from the request body --
/// so a PUT that would silently clear a working signing secret on a
/// signed_webhook instance can never reach here. Any future caller that
/// bypasses that route must preserve the same invariant itself, or
/// re-fetch and re-pass the existing values rather than passing `None`.
pub async fn put_channel_instance(
    pool: &PgPool,
    id: &str,
    type_: &str,
    config: &serde_json::Value,
    ceiling_role: Option<&str>,
    verification_credential: Option<&str>,
    verification_namespace: Option<&str>,
    oidc: Option<&serde_json::Value>,
    system_prompt: Option<&str>,
    group_policy: crate::GroupPolicy,
    output: &crate::OutputSettings,
    conversation_retention_days: Option<i32>,
) -> anyhow::Result<ChannelInstancePutOutcome> {
    put_channel_instance_expecting(
        pool,
        id,
        type_,
        config,
        ceiling_role,
        verification_credential,
        verification_namespace,
        oidc,
        system_prompt,
        group_policy,
        output,
        conversation_retention_days,
        &OidcExpectation::Any,
    )
    .await
}

/// [`put_channel_instance`] that first checks, under the instance lock, that the stored `oidc` override is `expected` (else
/// [`OidcOverrideChanged`]), and that in the same transaction removes the group memberships the override can no longer vouch for:
/// those sourced from the previous override's issuer when it is cleared or changed, and those sourced from the new override's issuer
/// unless it carries `groups: true`.
#[allow(clippy::too_many_arguments)] // the one write behind `put_channel_instance`, plus the stored-override expectation
pub async fn put_channel_instance_expecting(
    pool: &PgPool,
    id: &str,
    type_: &str,
    config: &serde_json::Value,
    ceiling_role: Option<&str>,
    verification_credential: Option<&str>,
    verification_namespace: Option<&str>,
    oidc: Option<&serde_json::Value>,
    system_prompt: Option<&str>,
    group_policy: crate::GroupPolicy,
    output: &crate::OutputSettings,
    conversation_retention_days: Option<i32>,
    expected_oidc: &OidcExpectation,
) -> anyhow::Result<ChannelInstancePutOutcome> {
    // Database constraint refusals are classified into a typed
    // `PutInstanceConflict` payload on the way out (`TypeChanged` and every
    // other error pass through untouched).
    let result: anyhow::Result<ChannelInstancePutOutcome> = async {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("channel_instance:{id}"))
            .execute(&mut *tx)
            .await?;

        let existing: Option<ExistingInstance> = sqlx::query_as(
            "SELECT type, group_policy, output, conversation_retention_days, oidc FROM channel_instance WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        expected_oidc.check(existing.as_ref().and_then(|e| e.4.as_ref()))?;

        match existing {
            Some((existing_type, previous_group_policy, previous_output, previous_days, previous_oidc)) => {
                if existing_type != type_ {
                    return Err(TypeChanged {
                        id: id.to_string(),
                        existing_type,
                        attempted_type: type_.to_string(),
                    }
                    .into());
                }
                // Both new columns are written every call, same cadence as
                // `config` -- rotating a signing secret is "PUT again with the
                // new verification_credential", never a separate rotate verb
                // (unlike the machine-generated bearer credential, which has
                // its own `rotate_channel_instance_credential`).
                sqlx::query(
                    "UPDATE channel_instance SET config = $2, verification_credential = $3, \
                     verification_namespace = $4, oidc = $5, ceiling_role = $6, system_prompt = $7, group_policy = $8, output = $9, \
                     conversation_retention_days = $10 WHERE id = $1",
                )
                .bind(id)
                .bind(config)
                .bind(verification_credential)
                .bind(verification_namespace)
                .bind(oidc)
                .bind(ceiling_role)
                .bind(system_prompt)
                .bind(group_policy.as_db_str())
                .bind(output.to_value())
                .bind(conversation_retention_days)
                .execute(&mut *tx)
                .await?;
                let purged_group_memberships = purge_override_groups(&mut tx, previous_oidc.as_ref(), oidc).await?;
                crate::registry_generation::bump(&mut tx).await?;
                tx.commit().await?;
                Ok(ChannelInstancePutOutcome::Updated {
                    previous_group_policy: crate::GroupPolicy::from_db_str(&previous_group_policy)?,
                    previous_output: crate::OutputSettings::from_stored(&previous_output),
                    previous_conversation_retention_days: previous_days,
                    previous_oidc,
                    purged_group_memberships,
                })
            }
            None => {
                let credential = generate_credential();
                let hashed = hash_credential(&credential);
                sqlx::query(
                    "INSERT INTO channel_instance \
                     (id, type, config, credential_ref, verification_credential, verification_namespace, oidc, ceiling_role, system_prompt, group_policy, output, \
                      conversation_retention_days) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                )
                .bind(id)
                .bind(type_)
                .bind(config)
                .bind(&hashed)
                .bind(verification_credential)
                .bind(verification_namespace)
                .bind(oidc)
                .bind(ceiling_role)
                .bind(system_prompt)
                .bind(group_policy.as_db_str())
                .bind(output.to_value())
                .bind(conversation_retention_days)
                .execute(&mut *tx)
                .await?;
                let purged_group_memberships = purge_override_groups(&mut tx, None, oidc).await?;
                crate::registry_generation::bump(&mut tx).await?;
                tx.commit().await?;
                Ok(ChannelInstancePutOutcome::Created { credential, purged_group_memberships })
            }
        }
    }
    .await;
    result.map_err(|e| match classify_put_conflict(&e) {
        Some(c) => e.context(c),
        None => e,
    })
}

/// Why `put_channel_instance` was refused by a database constraint. Attached
/// as the anyhow payload (like `TypeChanged`) so the admin route maps it by
/// variant instead of matching SQLSTATEs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutInstanceConflict {
    /// FK violation (23503) of `channel_instance_type_fkey` (`channel_instance.type` to `channel_manifest.type`): no such channel
    /// type. A 23503 from any other constraint is deliberately NOT classified.
    UnknownChannelType,
    /// Unique violation (23505) of `channel_instance_verification_credential_idx`:
    /// another instance already uses this signing secret. A 23505 from any other
    /// constraint (e.g. the primary key) is deliberately NOT classified.
    VerificationCredentialInUse,
}

impl std::fmt::Display for PutInstanceConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownChannelType => write!(f, "unknown channel type: no channel_manifest row"),
            Self::VerificationCredentialInUse => {
                write!(f, "verification_credential is already bound to a different channel instance")
            }
        }
    }
}
impl std::error::Error for PutInstanceConflict {}

fn classify_put_conflict(e: &anyhow::Error) -> Option<PutInstanceConflict> {
    let db = e.downcast_ref::<sqlx::Error>()?.as_database_error()?;
    match db.code().as_deref() {
        Some("23503") if db.constraint() == Some("channel_instance_type_fkey") => {
            Some(PutInstanceConflict::UnknownChannelType)
        }
        Some("23505")
            if db.constraint() == Some("channel_instance_verification_credential_idx") =>
        {
            Some(PutInstanceConflict::VerificationCredentialInUse)
        }
        _ => None,
    }
}

type ChannelInstanceRow = (
    String,
    String,
    serde_json::Value,
    Option<String>,
    Option<String>,
    Option<serde_json::Value>,
    Option<String>,
    Option<String>,
    String,
    serde_json::Value,
    Option<i32>,
);

fn channel_instance_from_row(row: ChannelInstanceRow) -> anyhow::Result<ChannelInstance> {
    let (
        id,
        type_,
        config,
        verification_credential,
        verification_namespace,
        oidc,
        ceiling_role,
        system_prompt,
        group_policy,
        output,
        conversation_retention_days,
    ) = row;
    Ok(ChannelInstance {
        id,
        type_,
        config,
        ceiling_role,
        verification_credential,
        verification_namespace,
        oidc,
        system_prompt,
        group_policy: crate::GroupPolicy::from_db_str(&group_policy)?,
        output: crate::OutputSettings::from_stored(&output),
        conversation_retention_days,
    })
}

const CHANNEL_INSTANCE_COLUMNS: &str =
    "id, type, config, verification_credential, verification_namespace, oidc, ceiling_role, system_prompt, group_policy, output, conversation_retention_days";

/// The instance's operator system prompt, `None` when unset (or no such instance).
pub async fn channel_instance_system_prompt(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<String>> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT system_prompt FROM channel_instance WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// The instance's `oidc` override, `None` when it has none (or does not exist).
pub async fn channel_instance_oidc(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let row: Option<Option<serde_json::Value>> =
        sqlx::query_scalar("SELECT oidc FROM channel_instance WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// The `oidc.issuer` strings (as stored) of every channel instance's override except `except_id`'s own. The caller compares them
/// by its own rule; an instance without an override, or whose override lacks an issuer, contributes nothing.
pub async fn other_override_issuers(
    pool: &PgPool,
    except_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT oidc->>'issuer' FROM channel_instance \
         WHERE id <> $1 AND oidc IS NOT NULL AND oidc->>'issuer' IS NOT NULL",
    )
    .bind(except_id)
    .fetch_all(pool)
    .await?)
}

pub async fn get_channel_instance(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<ChannelInstance>> {
    let row: Option<ChannelInstanceRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_INSTANCE_COLUMNS} FROM channel_instance WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(channel_instance_from_row).transpose()
}

pub async fn list_channel_instances(pool: &PgPool) -> anyhow::Result<Vec<ChannelInstance>> {
    let rows: Vec<ChannelInstanceRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_INSTANCE_COLUMNS} FROM channel_instance ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(channel_instance_from_row).collect()
}

/// Mints a fresh credential for an existing instance and stores its hash;
/// the OLD hash is simply overwritten, so the old plaintext credential
/// stops verifying immediately (A4: "the old one is invalid immediately").
/// `Ok(None)` if `id` does not exist -- callers map that to 404, not 500.
pub async fn rotate_channel_instance_credential(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<String>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{id}"))
        .execute(&mut *tx)
        .await?;

    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if !exists {
        return Ok(None);
    }

    let credential = generate_credential();
    let hashed = hash_credential(&credential);
    sqlx::query(
        "UPDATE channel_instance SET credential_ref = $2, credential_generation = credential_generation + 1 WHERE id = $1",
    )
    .bind(id)
    .bind(&hashed)
    .execute(&mut *tx)
    .await?;
    crate::signal::notify(&mut tx, crate::signal::Channel::Revoke, id).await?;
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit().await?;
    Ok(Some(credential))
}

/// Deletes `channel_instance` and every `role_binding` whose subject is it
/// (A4: `role_binding.subject_id` carries no FK -- 0002_rbac.sql's
/// deliberate polymorphic-reference design -- so a reused id would
/// otherwise silently inherit a stale ceiling from bindings nobody meant
/// to keep). Refuses with `ScheduleInUse` while any `schedule` row still
/// references this instance -- checked and refused BEFORE either delete
/// runs, inside the same transaction, so a live schedule can never observe
/// its channel_instance's bindings vanish out from under it.
///
/// Fix round 1 (TOCTOU): the EXISTS-schedule check above and this whole
/// delete run under the `channel_instance:<id>` advisory lock taken at the
/// top of this function. That lock is what actually closes the race, not
/// the transaction boundary alone -- `crate::schedule::create_schedule`
/// takes the SAME lock (same key derivation) before its own INSERT, so a
/// concurrent schedule creation for this instance is serialized against
/// this delete rather than merely reading a stale "not in use" verdict:
/// either it commits first and this function's EXISTS check sees it and
/// refuses, or this delete commits first and that insert targets an id
/// that's already gone. Before this fix, `create_schedule` took no lock at
/// all (`schedule.channel_instance_id` carries no FK -- migration 0008
/// dropped it), so a schedule could be inserted in the window between the
/// EXISTS check and this transaction's commit, becoming exactly the kind
/// of orphaned reference this check exists to prevent.
///
/// Cancelled schedules (G2) do not count: their rows are kept but can never
/// fire. A *failed* schedule still blocks -- cancel it with
/// `kubeclaw-admin schedule cancel` first.
pub async fn delete_channel_instance(pool: &PgPool, id: &str) -> anyhow::Result<bool> {
    Ok(delete_channel_instance_expecting(pool, id, &OidcExpectation::Any).await?.0)
}

/// [`delete_channel_instance`] that checks the stored `oidc` override is `expected` under the instance lock (else
/// [`OidcOverrideChanged`]) and removes, in the same transaction, the group memberships sourced from the override's issuer.
/// Returns whether the instance existed and how many memberships were removed.
pub async fn delete_channel_instance_expecting(
    pool: &PgPool,
    id: &str,
    expected_oidc: &OidcExpectation,
) -> anyhow::Result<(bool, u64)> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{id}"))
        .execute(&mut *tx)
        .await?;

    let stored: Option<Option<serde_json::Value>> =
        sqlx::query_scalar("SELECT oidc FROM channel_instance WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    expected_oidc.check(stored.as_ref().and_then(|o| o.as_ref()))?;
    let Some(previous_oidc) = stored else {
        return Ok((false, 0));
    };

    let has_schedule: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM schedule WHERE channel_instance_id = $1 AND cancelled_at IS NULL)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if has_schedule {
        return Err(ScheduleInUse(id.to_string()).into());
    }

    sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let purged = purge_override_groups(&mut tx, previous_oidc.as_ref(), None).await?;

    // The cascade removed the instance's sessions and outbound rows; replicas drop their streams on the signal.
    crate::signal::notify(&mut tx, crate::signal::Channel::Revoke, id).await?;
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit().await?;
    Ok((true, purged))
}

/// `(id, credential_ref, credential_generation)` of each of `instances` that exists, in one query, ordered by id.
pub async fn credential_states(
    pool: &PgPool,
    instances: &[String],
) -> anyhow::Result<Vec<(String, Option<String>, i64)>> {
    Ok(sqlx::query_as(
        "SELECT id, credential_ref, credential_generation FROM channel_instance WHERE id = ANY($1) ORDER BY id",
    )
    .bind(instances)
    .fetch_all(pool)
    .await?)
}

/// `set_acks` that also returns the value the column held before the write (`None`: no such instance), read and
/// replaced in one statement so concurrent Registers each see the other's value.
pub async fn set_acks_returning_previous(
    pool: &PgPool,
    instance: &str,
    acks: bool,
) -> anyhow::Result<Option<bool>> {
    let mut tx = pool.begin().await?;
    let previous: Option<bool> = sqlx::query_scalar(
        "WITH old AS (SELECT acks FROM channel_instance WHERE id = $1 FOR UPDATE) \
         UPDATE channel_instance SET acks = $2 FROM old WHERE id = $1 RETURNING old.acks",
    )
    .bind(instance)
    .bind(acks)
    .fetch_optional(&mut *tx)
    .await?;
    // Only a changed flag is a registry change: a reconnect storm re-declaring the same value must not bump or notify.
    if previous.is_some_and(|p| p != acks) {
        crate::registry_generation::bump(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(previous)
}

/// #155: records the `Features.acks` the instance's latest Register declared. `true` iff the instance exists. Bumps the registry
/// generation only when the stored value changed (through `set_acks_returning_previous`).
pub async fn set_acks(pool: &PgPool, instance: &str, acks: bool) -> anyhow::Result<bool> {
    Ok(set_acks_returning_previous(pool, instance, acks).await?.is_some())
}

/// #155: every instance's `acks` flag, for the coordinator's startup cache.
pub async fn load_acks_flags(db: impl sqlx::PgExecutor<'_>) -> anyhow::Result<Vec<(String, bool)>> {
    Ok(sqlx::query_as("SELECT id, acks FROM channel_instance")
        .fetch_all(db)
        .await?)
}

// Reads moved out of the coordinator (spec docs/specs/2026-11-30-v2-store-boundary.md): SQL verbatim, the raw
// `sqlx::Error` returned so each call site keeps its own error mapping.

/// `SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)`.
pub async fn channel_instance_exists(
    db: impl sqlx::PgExecutor<'_>,
    id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
        .bind(id)
        .fetch_one(db)
        .await
}

/// The instance's `credential_ref` (the stored SHA-256 hex digest): outer `None` when the instance does not exist, inner
/// `None` when it has no credential.
pub async fn channel_instance_credential_ref(
    db: impl sqlx::PgExecutor<'_>,
    id: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
}

/// The signed-webhook inputs of an instance: `(manifest verification_config, instance verification_credential, instance
/// verification_namespace)`, joined through `channel_instance.type`; `None` when there is no such instance or manifest.
pub async fn signed_webhook_config(
    db: impl sqlx::PgExecutor<'_>,
    instance_id: &str,
) -> Result<Option<(Option<serde_json::Value>, Option<String>, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT m.verification_config, i.verification_credential, i.verification_namespace \
         FROM channel_instance i JOIN channel_manifest m ON m.type = i.type \
         WHERE i.id = $1",
    )
    .bind(instance_id)
    .fetch_optional(db)
    .await
}

/// `(manifest verification, instance ceiling_role)` of an instance, joined through `channel_instance.type`.
pub async fn channel_verification_and_ceiling_role(
    db: impl sqlx::PgExecutor<'_>,
    instance_id: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT cm.verification, ci.ceiling_role FROM channel_instance ci \
         JOIN channel_manifest cm ON cm.type = ci.type WHERE ci.id = $1",
    )
    .bind(instance_id)
    .fetch_optional(db)
    .await
}

/// `(instance id, role name)` for every role bound to an instance of channel type `type_`, ordered by instance then role.
pub async fn channel_instance_roles_of_type(
    db: impl sqlx::PgExecutor<'_>,
    type_: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT ci.id, r.name FROM channel_instance ci \
         JOIN role_binding rb ON rb.subject_kind = 'channel_instance' AND rb.subject_id = ci.id \
         JOIN role r ON r.id = rb.role_id WHERE ci.type = $1 ORDER BY ci.id, r.name",
    )
    .bind(type_)
    .fetch_all(db)
    .await
}

/// Which of `names` are registered capabilities (`SELECT name FROM capability_manifest WHERE name = ANY($1)`).
pub async fn existing_capability_names(
    db: impl sqlx::PgExecutor<'_>,
    names: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM capability_manifest WHERE name = ANY($1)")
        .bind(names)
        .fetch_all(db)
        .await
}

/// One `tool_manifest` row as the coordinator's `load_all_tool_manifests` selects it (JSONB columns cast to text). A
/// struct, not a tuple: the columns are past sqlx's 16-tuple limit.
#[derive(sqlx::FromRow)]
pub struct ToolManifestSqlRow {
    pub name: String,
    pub image: String,
    pub description: String,
    pub schema_text: String,
    pub credentials: Vec<String>,
    pub resources_text: String,
    pub timeout_seconds: i32,
    pub needs_workspace: bool,
    pub uses_text: String,
    pub identity_claims_text: Option<String>,
    pub background_text: Option<String>,
    pub user_services: bool,
    pub gates_text: String,
    pub scratch_mib: Option<i32>,
    pub run_as_text: Option<String>,
    pub shm_mib: Option<i32>,
    pub exec_text: Option<String>,
    pub volumes_text: Option<String>,
    pub network: Option<String>,
}

/// Every `tool_manifest` row, JSONB columns fetched cast to `::text` (the coordinator parses them with `serde_json`).
pub async fn load_tool_manifest_sql_rows(
    db: impl sqlx::PgExecutor<'_>,
) -> Result<Vec<ToolManifestSqlRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT name, image, description, args_json_schema::text AS schema_text, credentials,
                  resources::text AS resources_text, timeout_seconds, needs_workspace, uses::text AS uses_text,
                  identity_claims::text AS identity_claims_text,
                  -- the background pair is folded for the same reason as run_as below.
                  (CASE WHEN background_deadline_seconds IS NULL THEN NULL
                        ELSE jsonb_build_object('deadline_seconds', background_deadline_seconds,
                                                'reporting', background_reporting) END)::text AS background_text,
                  user_services,
                  -- requires_approval and parallel_safe are folded into one value for the same reason (the tuple would pass 16).
                  jsonb_build_object('requires_approval', requires_approval, 'parallel_safe', parallel_safe)::text AS gates_text,
                  scratch_mib,
                  -- run_as_uid/gid are folded into one value: the 14 existing columns plus 2 reach sqlx's 16-tuple limit.
                  (CASE WHEN run_as_uid IS NULL THEN NULL
                        ELSE jsonb_build_object('uid', run_as_uid, 'gid', run_as_gid) END)::text AS run_as_text,
                  shm_mib,
                  exec::text AS exec_text,
                  volumes::text AS volumes_text,
                  network
           FROM tool_manifest"#,
    )
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod put_conflict_tests {
    use super::*;
    use std::borrow::Cow;

    /// `sqlx::error::DatabaseError` double reporting a chosen SQLSTATE and
    /// constraint name (a real `PgDatabaseError` cannot be built off the wire).
    #[derive(Debug)]
    struct FakeDbError {
        code: &'static str,
        constraint: Option<&'static str>,
    }
    impl std::fmt::Display for FakeDbError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "fake db error {}", self.code)
        }
    }
    impl std::error::Error for FakeDbError {}
    impl sqlx::error::DatabaseError for FakeDbError {
        fn message(&self) -> &str {
            "fake db error"
        }
        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.code))
        }
        fn constraint(&self) -> Option<&str> {
            self.constraint
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::UniqueViolation
        }
    }

    fn fake(code: &'static str, constraint: Option<&'static str>) -> anyhow::Error {
        anyhow::Error::new(sqlx::Error::Database(Box::new(FakeDbError { code, constraint })))
    }

    #[test]
    fn fk_violation_is_unknown_channel_type() {
        assert_eq!(
            classify_put_conflict(&fake("23503", Some("channel_instance_type_fkey"))),
            Some(PutInstanceConflict::UnknownChannelType)
        );
        // Any other FK violation, or one with no constraint name, stays an ordinary error.
        assert_eq!(classify_put_conflict(&fake("23503", None)), None);
        assert_eq!(
            classify_put_conflict(&fake("23503", Some("channel_instance_ceiling_role_fkey"))),
            None
        );
    }

    #[test]
    fn verification_credential_index_is_in_use() {
        assert_eq!(
            classify_put_conflict(&fake(
                "23505",
                Some("channel_instance_verification_credential_idx")
            )),
            Some(PutInstanceConflict::VerificationCredentialInUse)
        );
    }

    #[test]
    fn other_unique_violations_are_not_classified() {
        assert_eq!(classify_put_conflict(&fake("23505", Some("channel_instance_pkey"))), None);
        assert_eq!(classify_put_conflict(&fake("23505", None)), None);
    }

    #[test]
    fn right_constraint_name_with_a_different_sqlstate_is_not_in_use() {
        assert_eq!(
            classify_put_conflict(&fake(
                "23514",
                Some("channel_instance_verification_credential_idx")
            )),
            None
        );
    }

    #[test]
    fn non_database_errors_are_not_classified() {
        assert_eq!(classify_put_conflict(&anyhow::Error::new(sqlx::Error::PoolTimedOut)), None);
        assert_eq!(classify_put_conflict(&anyhow::anyhow!("boom")), None);
    }
}

#[cfg(test)]
mod task_budget_tests {
    use super::*;
    use crate::task_budget::TaskBudgetValues;
    use serde_json::json;

    const MAX: u64 = 1_000_000_000_000;

    #[test]
    fn task_budget_decl_shape_and_range() {
        for ok in [json!({"tokens": 1}), json!({"tokens": MAX}), json!({"cost_microusd": 5}), json!({"tokens": 3, "cost_microusd": MAX})] {
            let d: TaskBudgetDecl = serde_json::from_value(ok.clone()).unwrap();
            assert!(d.valid(), "{ok}");
        }
        // Parses but is not valid.
        for bad in [json!({}), json!({"tokens": 0}), json!({"tokens": MAX + 1}), json!({"cost_microusd": 0}), json!({"tokens": 4, "cost_microusd": MAX + 1})] {
            let d: TaskBudgetDecl = serde_json::from_value(bad.clone()).unwrap();
            assert!(!d.valid(), "{bad}");
        }
        // Does not parse.
        for bad in [json!({"tokens": -1}), json!({"tokens": 1.5}), json!({"tokens": "5"}), json!({"tokens": 1, "other": 2})] {
            assert!(serde_json::from_value::<TaskBudgetDecl>(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn effective_budget_is_the_per_member_minimum() {
        let d = |t: Option<u64>, c: Option<u64>| TaskBudgetDecl { tokens: t, cost_microusd: c };
        let v = |t: Option<i64>, c: Option<i64>| Some(TaskBudgetValues { tokens: t, cost_microusd: c });
        let m = d(Some(100), Some(50));
        assert_eq!(TaskBudgetDecl::effective(None, None), None);
        assert_eq!(TaskBudgetDecl::effective(Some(&m), None), v(Some(100), Some(50)));
        assert_eq!(TaskBudgetDecl::effective(None, Some(&m)), v(Some(100), Some(50)));
        assert_eq!(TaskBudgetDecl::effective(Some(&m), Some(&d(Some(10), Some(70)))), v(Some(10), Some(50)));
        // A body above the manifest never widens it.
        assert_eq!(TaskBudgetDecl::effective(Some(&m), Some(&d(Some(500), Some(500)))), v(Some(100), Some(50)));
        // A member on one side only.
        assert_eq!(TaskBudgetDecl::effective(Some(&d(Some(100), None)), Some(&d(None, Some(9)))), v(Some(100), Some(9)));
        assert_eq!(TaskBudgetDecl::effective(Some(&d(None, Some(8))), Some(&d(Some(7), None))), v(Some(7), Some(8)));
        // Empty declarations on both sides come out absent.
        assert_eq!(TaskBudgetDecl::effective(Some(&d(None, None)), Some(&d(None, None))), None);
    }

    #[test]
    fn uses_nested_calls_round_trips_and_omits_when_absent() {
        let u = Uses { nested_calls_per_task: Some(7), ..Default::default() };
        let j = serde_json::to_value(&u).unwrap();
        assert_eq!(j, json!({"llm": false, "capabilities": [], "nested_calls_per_task": 7}));
        assert_eq!(serde_json::from_value::<Uses>(j).unwrap(), u);
        assert!(serde_json::to_value(Uses::default()).unwrap().get("nested_calls_per_task").is_none());
        assert!(u.is_empty(), "the member is not a gateway target");
    }

    #[test]
    fn uses_with_task_budget_round_trips_and_omits_when_absent() {
        let u = Uses { task_budget: Some(TaskBudgetDecl { tokens: Some(9), cost_microusd: None }), ..Default::default() };
        let j = serde_json::to_value(&u).unwrap();
        assert_eq!(j, json!({"llm": false, "capabilities": [], "task_budget": {"tokens": 9}}));
        assert_eq!(serde_json::from_value::<Uses>(j).unwrap(), u);
        assert!(u.is_empty(), "a task budget alone mints no delegation");
        assert!(serde_json::to_value(Uses::default()).unwrap().get("task_budget").is_none());
    }
}

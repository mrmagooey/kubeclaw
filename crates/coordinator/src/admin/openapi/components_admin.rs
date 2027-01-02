//! The component schemas of the operator (`/admin/*`) API: objects shared by several routes, written once.

use kubeclaw_proto::SchemaKind;
use serde_json::Value;

use super::schema::*;

pub const USER_STATUSES: &[&str] = &["active", "disabled", "pending"];

/// A user as the operator routes show it.
fn user() -> Value {
    obj(vec![
        ("id", uuid()),
        ("username", string()),
        ("status", enum_of(USER_STATUSES)),
        ("created_at", ts_or_null()),
        ("status_changed_at", ts_or_null()),
        ("integration", boolean()),
    ])
}

/// An export as the user routes show it: the metadata of one file a run left under `/work/out`.
fn export_item() -> Value {
    obj(vec![
        ("id", uuid()),
        ("path", string()),
        ("size", integer()),
        ("sha256", nullable(string())),
        ("run_id", nullable(uuid())),
        ("sandbox", string()),
        ("created_at", ts()),
        ("expires_at", ts_or_null()),
        (
            "anchor",
            one_of(vec![
                obj(vec![("task", uuid())]),
                obj(vec![("run", uuid())]),
                obj(vec![("turn", string())]),
            ]),
        ),
        ("capability", nullable(string())),
    ])
}

fn erase_report() -> Value {
    obj(vec![
        ("conversations_erased", integer()),
        ("native_identity_scrubbed", integer()),
        ("schedules_removed", integer()),
        ("tasks_scrubbed", integer()),
        ("services_removed", integer()),
        ("secrets_removed", integer()),
        ("role_bindings_removed", integer()),
        ("conversation_members_removed", integer()),
        ("rationale_scrubbed", integer()),
        ("access_grants_removed", integer()),
        ("delegate_decisions_cleared", integer()),
        ("volumes_pending", integer()),
    ])
}

fn registration() -> Value {
    obj(vec![
        ("mode", enum_of(&super::enums::registration_modes())),
        ("allowed_groups", array(string())),
        ("allowed_email_domains", array(string())),
        ("pending_max", integer()),
        ("updated_at", ts()),
        ("updated_by", nullable(r("UserRef"))),
    ])
}

fn identity() -> Value {
    obj(vec![
        ("user", r("UserRef")),
        ("provider", string()),
        ("subject", string()),
        ("fingerprint_pinned", boolean()),
        ("needs_relink", boolean()),
    ])
}

fn role() -> Value {
    obj(vec![
        ("name", string()),
        ("permissions", array(r("Permission"))),
    ])
}

fn binding() -> Value {
    obj(vec![
        ("role", string()),
        (
            "subject_kind",
            enum_of(&super::enums::budget_subject_kinds()),
        ),
        ("subject", string()),
        ("user", nullable(r("UserRef"))),
    ])
}

fn group() -> Value {
    obj(vec![
        ("name", string()),
        ("local_members", integer()),
        ("idp_members", integer()),
    ])
}

fn via() -> Value {
    obj(vec![
        ("role", string()),
        ("subject_kind", enum_of(&["user", "group"])),
        ("group", nullable(string())),
    ])
}

fn effective_permission() -> Value {
    obj(vec![
        ("verb", enum_of(&super::enums::verbs())),
        ("resource", string()),
        ("via", array(r("PermissionVia"))),
    ])
}

/// A grant of the user as shown inside the effective-permissions report: the counterpart under `key`.
fn delegated_grant(counterpart: &str) -> Value {
    obj(vec![
        ("id", uuid()),
        (counterpart, r("UserRef")),
        ("scopes", array(r("Scope"))),
        ("expires_at", ts_or_null()),
        ("active", boolean()),
    ])
}

fn effective_permissions() -> Value {
    let delegated = obj(vec![
        ("as_delegate", array(delegated_grant("target"))),
        ("as_target", array(delegated_grant("delegate"))),
        ("truncated", boolean()),
    ]);
    obj(vec![
        ("user", r("UserRef")),
        ("status", enum_of(USER_STATUSES)),
        ("permissions", array(r("EffectivePermission"))),
        ("is_operator", boolean()),
        // `null` for a caller without `read admin:access_grants`.
        ("delegated", nullable(delegated)),
        (
            "api_keys",
            obj(vec![
                ("count", integer()),
                ("approvals_count", integer()),
                ("tool_scoped_count", integer()),
            ]),
        ),
        (
            "ceiling",
            nullable(obj(vec![
                ("channel_instance", string()),
                ("roles", array(string())),
                ("cap_role", nullable(string())),
                ("permissions", array(r("Permission"))),
            ])),
        ),
        ("effective_on_channel", nullable(array(r("Permission")))),
    ])
}

fn authz_check() -> Value {
    obj(vec![
        ("user", r("UserRef")),
        ("allowed", boolean()),
        ("reason", enum_of(&super::enums::access_reasons())),
        (
            "matched",
            nullable(obj(vec![
                ("verb", enum_of(&super::enums::verbs())),
                ("resource", string()),
                ("via", array(r("PermissionVia"))),
            ])),
        ),
        (
            "ceiling",
            nullable(obj(vec![
                ("roles", array(string())),
                ("cap_role", nullable(string())),
                ("allowed", boolean()),
            ])),
        ),
        ("user_status", enum_of(USER_STATUSES)),
    ])
}

fn watchers() -> Value {
    let operator = obj(vec![
        ("user", r("UserRef")),
        ("via", array(r("PermissionVia"))),
        ("sees", array(enum_of(&crate::admin::watchers_routes::SEES))),
    ]);
    obj(vec![
        ("user", r("UserRef")),
        // `null` for a caller without `read admin:access_grants`.
        ("delegates", nullable(array(r("AccessGrant")))),
        ("operators", array(operator)),
        ("truncated", boolean()),
    ])
}

/// The operator's approval view: the owner's object (without `arguments`) plus the owner as `user`.
fn admin_approval() -> Value {
    let mut props = super::components::approval_props();
    props.push(("user", r("UserRef")));
    obj(props)
}

fn agent_profile() -> Value {
    obj(vec![
        ("name", string()),
        ("description", string()),
        ("system_prompt", string()),
        ("model", nullable(string())),
        ("tools", array(string())),
        ("max_iterations", integer()),
        ("effective_max_iterations", integer()),
        ("max_output_tokens", nullable(integer())),
        ("timeout_secs", integer()),
        ("default_deadline_secs", integer()),
        ("modes", enum_of(&super::enums::agent_modes())),
        ("thinking_budget_tokens", nullable(integer())),
        ("updated_at", ts()),
    ])
}

/// The keys every run of the operator views carries (`run_view::base` and the agent counters).
fn op_run_base(kind: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("kind", constant(kind)),
        ("user", r("UserRef")),
        ("status", r("RunStatus")),
        ("terminal", boolean()),
        ("created_at", ts()),
        ("started_at", ts_or_null()),
        ("ended_at", ts_or_null()),
        ("deadline_at", ts_or_null()),
        ("approvals", boolean()),
        ("api_key", nullable(r("ApiKeyLabel"))),
        ("profile", string()),
        ("iterations", integer()),
        ("tool_calls", integer()),
        ("model_calls", integer()),
        ("input_tokens", integer()),
        ("output_tokens", integer()),
        ("approval_count", integer()),
        ("is_error", nullable(boolean())),
        ("mode", enum_of(&["foreground", "background"])),
        ("conversation_id", uuid()),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("parent_turn_id", string()),
        ("parent_tool_use_id", string()),
        ("task_id", nullable(uuid())),
        ("model", nullable(string())),
        ("started_by", enum_of(&super::enums::started_by())),
        ("started_via", nullable(string())),
        ("parent_task", nullable(r("ParentTask"))),
    ]
}

/// The progress keys of an operator run view; a direct tool call omits them.
fn op_run_progress() -> Vec<(&'static str, Value)> {
    vec![
        ("progress", nullable(string())),
        ("progress_at", ts_or_null()),
    ]
}

/// The operator's view of an agent run (list item).
fn op_agent_run_item() -> Value {
    let mut p = op_run_base("agent_run");
    p.extend(op_run_progress());
    p.push(("result_preview", string()));
    obj(p)
}

/// The operator's view of a direct tool call: it names the tool and withholds the task, the result, the preview and the attachments.
/// The keys of a task-bound direct tool call in the operator views (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the bound task
/// with its id and the subject as a full user reference; both `null` for an unbound call.
fn op_binding(p: &mut Vec<(&'static str, Value)>) {
    p.push((
        "bound_task",
        nullable(obj(vec![
            ("id", uuid()),
            ("capability", string()),
            ("external_id", string()),
        ])),
    ));
    p.push(("subject", nullable(r("UserRef"))));
}

fn op_tool_call_item() -> Value {
    let mut p = op_run_base("tool_call");
    p.push(("tool", nullable(string())));
    op_binding(&mut p);
    obj(p)
}

fn op_run_detail(mut p: Vec<(&'static str, Value)>) -> Value {
    p.extend([
        // The profile as it was when the run was admitted: a stored copy of an operator document (the agent profile), kept open on purpose.
        ("profile_snapshot", any()),
        // The qualified names of the tools the run may call (`effective_tools`).
        ("effective_tools", array(string())),
        ("owner_instance", nullable(uuid())),
        ("lease_until", ts_or_null()),
        ("resume_count", integer()),
        ("compactions", integer()),
        ("run_depth", integer()),
        ("parent_run_id", nullable(uuid())),
        ("pending_approval_id", nullable(uuid())),
    ]);
    obj(p)
}

/// `kubeclaw_store::agent_run::RunAttachment`: the summary of an attachment handle at admission, no bytes.
fn run_attachment() -> Value {
    obj(vec![
        ("handle", string()),
        ("sha256", string()),
        ("mime", string()),
        ("size", integer()),
        ("name", nullable(string())),
    ])
}

fn op_agent_run() -> Value {
    let mut p = op_run_base("agent_run");
    p.extend(op_run_progress());
    p.extend([
        ("result_preview", string()),
        ("task", string()),
        ("attachments", array(run_attachment())),
    ]);
    op_run_detail(p)
}

fn op_tool_call() -> Value {
    let mut p = op_run_base("tool_call");
    p.push(("tool", nullable(string())));
    op_binding(&mut p);
    op_run_detail(p)
}

fn task_props() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("source", string()),
        ("capability", string()),
        ("external_id", string()),
        ("user", r("UserRef")),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("origin_turn_id", string()),
        ("description", string()),
        ("status", enum_of(&super::enums::task_statuses())),
        ("delivery", enum_of(&super::enums::delivery_statuses())),
        ("delivery_attempts", integer()),
        ("delivery_reason", nullable(string())),
        ("created_at", ts()),
        ("deadline_at", ts()),
        ("ended_at", ts_or_null()),
        ("delivered_at", ts_or_null()),
        ("group", nullable(string())),
        ("cancelled_by", nullable(r("UserRef"))),
        ("cancelled_by_capability", nullable(string())),
        ("cancel_reason", nullable(string())),
        ("cancel_note", nullable(string())),
        ("progress", nullable(string())),
        ("progress_at", ts_or_null()),
        ("result_is_error", nullable(boolean())),
        ("result_preview", nullable(string())),
        ("result_filtered", enum_of(&super::enums::filtered())),
        ("result_pruned_at", ts_or_null()),
        ("nested_calls", integer()),
        ("parent_task", nullable(r("ParentTask"))),
        ("budget", nullable(r("TaskBudget"))),
        ("spent", nullable(r("TaskSpent"))),
    ]
}

fn tree_child_schema() -> Value {
    obj(vec![
        ("task_id", uuid()),
        ("run_id", nullable(uuid())),
        ("kind", enum_of(&["agent_run", "tool_call"])),
        ("profile", string()),
        ("status", enum_of(&super::enums::task_statuses())),
        ("run_status", nullable(string())),
        ("cancel_reason", nullable(string())),
        ("created_at", ts()),
        ("ended_at", ts_or_null()),
        ("progress", nullable(string())),
        ("progress_at", ts_or_null()),
    ])
}

fn schedule() -> Value {
    let trigger = one_of(vec![obj(vec![("cron", string())]), obj(vec![("at", ts())])]);
    obj(vec![
        ("id", uuid()),
        ("user", r("UserRef")),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("trigger", trigger),
        ("next_fire_at", ts_or_null()),
        ("payload", string()),
        ("status", enum_of(&["active", "cancelled", "failed"])),
        ("failed_reason", nullable(string())),
        ("pending_delivery", boolean()),
        ("created_at", ts()),
        ("cancelled_at", ts_or_null()),
        ("cancelled_by", nullable(r("UserRef"))),
    ])
}

/// A registry manifest document: the published JSON Schema of its kind (`crates/proto/schemas/`), as is, without its `$schema` and
/// `title` (they belong to the file, not to a component). Its own open maps stay open.
fn manifest(kind: SchemaKind) -> Value {
    let mut doc = kubeclaw_proto::manifest_document(kind).unwrap_or_default();
    if let Some(m) = doc.as_object_mut() {
        m.remove("$schema");
        m.remove("title");
    }
    doc
}

/// The shape a stored manifest is SERVED in: the published schema's structure (keys, types, enums, closed objects) without its value
/// limits (`pattern`, lengths, bounds, item counts). A manifest stored under an older, looser rule still loads and lists (the write
/// refuses it only when it is put again), so a read must not be held to the limits of today's write.
fn read_manifest(kind: SchemaKind) -> Value {
    fn relax(v: &mut Value) {
        const LIMITS: &[&str] = &[
            "pattern",
            "minLength",
            "maxLength",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "minItems",
            "maxItems",
            "uniqueItems",
            "minProperties",
            "maxProperties",
            "multipleOf",
            "format",
        ];
        match v {
            Value::Object(m) => {
                for k in LIMITS {
                    m.remove(*k);
                }
                m.values_mut().for_each(relax);
            }
            Value::Array(a) => a.iter_mut().for_each(relax),
            _ => {}
        }
    }
    let mut doc = manifest(kind);
    relax(&mut doc);
    doc
}

/// `base` with `optional` keys that a response may add to the document (`warnings`).
fn with_optional(mut base: Value, key: &str, schema: Value) -> Value {
    base["properties"][key] = schema;
    base
}

fn health() -> Value {
    obj(vec![
        ("status", enum_of(&super::enums::health_statuses())),
        ("consecutive_failures", integer()),
        ("last_ok_at", ts_or_null()),
        ("last_checked_at", ts_or_null()),
        ("last_error", nullable(string())),
    ])
}

fn tool_surface() -> Value {
    let entry = obj(vec![
        ("name", string()),
        ("sha256", string()),
        ("status", enum_of(&["admitted", "dropped"])),
        ("reason", nullable(enum_of(&super::enums::drop_reasons()))),
        ("description", string()),
        ("title", nullable(string())),
        ("annotations", nullable(open_obj(vec![]))),
    ]);
    obj(vec![
        ("checked_at", ts_or_null()),
        ("changed_at", ts_or_null()),
        ("partial", boolean()),
        ("tools", array(entry)),
    ])
}

fn tool_output_rule() -> Value {
    obj(vec![
        ("name", string()),
        (
            "matcher",
            obj(vec![
                ("kind", enum_of(&["literal", "regex"])),
                ("value", string()),
            ]),
        ),
        ("action", enum_of(&["redact", "withhold"])),
        ("tools", array(string())),
        ("label", nullable(string())),
        ("rich", enum_of(&["keep", "drop"])),
        ("enabled", boolean()),
        ("apply_to_nested", boolean()),
        ("created_at", ts()),
        ("updated_at", ts()),
    ])
}

fn service() -> Value {
    obj(vec![
        ("id", uuid()),
        ("name", string()),
        ("user", nullable(r("UserRef"))),
        ("scope", enum_of(&super::enums::service_scopes())),
        ("url", string()),
        ("host", string()),
        ("port", integer()),
        ("path_prefix", string()),
        ("position", credential_position()),
        ("shared_secret", nullable(string())),
        ("status", enum_of(&super::enums::service_statuses())),
        ("origin_channel_instance", nullable(string())),
        ("origin_conversation", nullable(string())),
        ("created_by", nullable(r("UserRef"))),
        ("created_at", ts()),
        ("keys", integer()),
    ])
}

fn shared_secret() -> Value {
    obj(vec![
        ("kind", constant("shared")),
        ("name", string()),
        ("mode", enum_of(&super::enums::secret_modes())),
        ("external_ref", nullable(string())),
        ("version", integer()),
        ("updated_at", ts()),
        ("updated_by", nullable(r("UserRef"))),
    ])
}

fn user_secret_count() -> Value {
    obj(vec![
        ("kind", constant("per_user")),
        ("user", r("UserRef")),
        ("count", integer()),
    ])
}

/// A channel instance as served: the document plus the settings that are always present (`group_policy`, `output`).
fn channel_instance_read() -> Value {
    let base = read_manifest(SchemaKind::ManifestChannelInstance);
    let gp = base["properties"]["group_policy"].clone();
    let output = base["properties"]["output"].clone();
    extend(&base, vec![("group_policy", gp), ("output", output)])
}

/// The body of a channel instance PUT: the document; `output` and `conversation_retention_days` may be `null` (reset).
fn channel_instance_body() -> Value {
    let mut doc = manifest(SchemaKind::ManifestChannelInstance);
    for key in ["output", "conversation_retention_days"] {
        let inner = doc["properties"][key].clone();
        doc["properties"][key] = nullable(inner);
    }
    doc
}

/// A budget subject document: exactly one of the three keys.
fn budget_subject() -> Value {
    one_of(vec![
        obj(vec![("user", string())]),
        obj(vec![("group", string())]),
        obj(vec![("channel_instance", string())]),
    ])
}

/// The stored service position (`kubeclaw_broker::token::ServicePosition`, serialized with `type` as its tag).
fn credential_position() -> Value {
    let tagged =
        |kind: &str, key: &'static str| obj(vec![("type", constant(kind)), (key, string())]);
    one_of(vec![
        obj(vec![("type", constant("bearer"))]),
        tagged("header", "name"),
        tagged("basic", "username"),
        tagged("body", "field"),
        tagged("query", "param"),
        tagged("json_body", "field"),
    ])
}

/// A budget is one of two closed shapes, discriminated by `metric`: a `tokens` budget counts in integers, a `cost_usd` budget in decimal
/// dollar strings (`"25.50"`), for `limit` and `spent` alike.
fn budget() -> Value {
    let shape = |metric: &str, amount: Value| {
        obj(vec![
            ("subject", budget_subject()),
            ("metric", constant(metric)),
            ("period", enum_of(&super::enums::periods())),
            ("limit", amount.clone()),
            ("spent", amount),
            ("unpriced_calls", integer()),
            ("resets_at", ts()),
        ])
    };
    one_of(vec![
        shape("tokens", integer()),
        shape("cost_usd", string()),
    ])
}

fn usage_admin_report() -> Value {
    obj(vec![
        ("from_date", super::components::date()),
        ("to_date", super::components::date()),
        ("group_by", enum_of(&super::enums::group_bys())),
        ("rows", array(r("UsageRow"))),
    ])
}

fn usage_call() -> Value {
    obj(vec![
        ("id", integer()),
        ("created_at", ts()),
        ("user", r("UserRef")),
        ("channel_instance", nullable(string())),
        ("conversation_id", nullable(string())),
        ("turn_id", nullable(string())),
        ("agent_run_id", nullable(string())),
        ("source", enum_of(&super::enums::usage_sources())),
        ("via", nullable(string())),
        ("model", string()),
        ("input_tokens", integer()),
        ("cache_creation_tokens", integer()),
        ("cache_read_tokens", integer()),
        ("output_tokens", integer()),
        ("cost_usd", nullable(string())),
    ])
}

/// Exactly one of `user` and `channel_instance` (there is no global bucket): `validation::quota_subject_error` refuses anything else.
fn quota_subject() -> Value {
    one_of(vec![
        obj(vec![("user", string())]),
        obj(vec![("channel_instance", string())]),
    ])
}

fn quota_bucket() -> Value {
    obj(vec![
        ("subject", quota_subject()),
        ("kind", enum_of(&super::enums::quota_kinds())),
        ("capacity", number()),
        ("refill_per_second", number()),
        ("tokens", number()),
    ])
}

fn volume_class() -> Value {
    // A document like the manifests: keys that are not set are absent (the PUT answers what the body said).
    obj_opt(
        vec![
            ("name", string()),
            ("scope", enum_of(&kubeclaw_store::volume::SCOPES)),
            ("description", string()),
        ],
        vec![
            ("size_mib", integer()),
            ("storage_class", string()),
            ("idle_days", integer()),
            ("claim", string()),
            ("retain_seconds", integer()),
        ],
    )
}

fn volume_instance() -> Value {
    obj(vec![
        ("id", uuid()),
        ("class", string()),
        ("scope", enum_of(&["principal", "conversation", "task"])),
        ("user", r("UserRef")),
        ("conversation_id", nullable(uuid())),
        ("pvc_name", string()),
        ("size_mib", integer()),
        ("status", enum_of(&["ready", "busy", "erasing"])),
        ("stop_reason", nullable(string())),
        ("task_id", nullable(uuid())),
        ("holder_warm_id", nullable(uuid())),
        ("created_at", ts()),
        ("last_used_at", ts()),
    ])
}

fn volume_orphans() -> Value {
    let orphan = obj(vec![
        ("name", string()),
        ("volume_id", nullable(string())),
        ("class", nullable(string())),
        ("size", nullable(string())),
        ("created_at", ts()),
        ("age_secs", integer()),
    ]);
    obj(vec![
        ("held", boolean()),
        ("restored_at", ts_or_null()),
        ("dump", nullable(string())),
        ("orphans", array(orphan)),
        ("names_sha256", string()),
    ])
}

/// The ceiling of a task tree: a token count and a cost, each `null` when that measure is not capped.
fn task_budget_schema() -> Value {
    obj(vec![
        ("tokens", nullable(integer())),
        ("cost_microusd", nullable(integer())),
    ])
}

/// The operator components, by name.
pub fn schemas() -> Vec<(&'static str, Value)> {
    let mut all = vec![
        ("User", user()),
        ("UserEraseReport", erase_report()),
        ("Registration", registration()),
        ("Identity", identity()),
        ("Role", role()),
        ("Binding", binding()),
        (
            "BindingCreated",
            extend(
                &binding(),
                vec![
                    ("warnings", array(string())),
                    ("ceiling", nullable(string())),
                ],
            ),
        ),
        ("PermissionVia", via()),
        ("EffectivePermission", effective_permission()),
        ("EffectivePermissions", effective_permissions()),
        ("AuthzCheck", authz_check()),
        ("Watchers", watchers()),
        ("AdminApproval", admin_approval()),
        ("AgentProfile", agent_profile()),
        (
            "AgentProfilePut",
            extend(&agent_profile(), vec![("warnings", array(string()))]),
        ),
        ("OperatorAgentRunItem", op_agent_run_item()),
        ("OperatorToolCallItem", op_tool_call_item()),
        ("OperatorAgentRun", op_agent_run()),
        ("OperatorToolCall", op_tool_call()),
        (
            "ParentTask",
            obj(vec![("id", uuid()), ("external_id", string())]),
        ),
        ("TaskBudget", task_budget_schema()),
        (
            "TaskSpent",
            obj(vec![("tokens", integer()), ("cost_microusd", integer())]),
        ),
        ("Task", obj(task_props())),
        (
            "TaskToolCall",
            without(
                &obj(task_props()),
                &["description", "result_preview", "progress", "progress_at"],
            ),
        ),
        (
            "TaskDetail",
            extend(&obj(task_props()), vec![("result_content", any())]),
        ),
        (
            "Turn",
            obj(vec![
                ("id", string()),
                ("channel_instance", string()),
                ("conversation_ref", string()),
                ("user", r("UserRef")),
                ("status", enum_of(&["running", "queued"])),
                ("created_at", ts()),
                ("started_at", ts_or_null()),
                ("cancelling", boolean()),
            ]),
        ),
        ("Schedule", schedule()),
        ("ToolManifest", manifest(SchemaKind::ManifestTool)),
        ("Tool", read_manifest(SchemaKind::ManifestTool)),
        (
            "ToolPut",
            with_optional(
                read_manifest(SchemaKind::ManifestTool),
                "warnings",
                array(string()),
            ),
        ),
        ("SandboxManifest", manifest(SchemaKind::ManifestSandbox)),
        ("Sandbox", read_manifest(SchemaKind::ManifestSandbox)),
        (
            "SandboxPut",
            extend(
                &read_manifest(SchemaKind::ManifestSandbox),
                vec![("warnings", array(string()))],
            ),
        ),
        (
            "CapabilityManifest",
            manifest(SchemaKind::ManifestCapability),
        ),
        (
            "Capability",
            extend(
                &read_manifest(SchemaKind::ManifestCapability),
                vec![("health", r("CapabilityHealth"))],
            ),
        ),
        (
            "CapabilityPut",
            with_optional(
                extend(
                    &read_manifest(SchemaKind::ManifestCapability),
                    vec![("health", r("CapabilityHealth"))],
                ),
                "warnings",
                array(string()),
            ),
        ),
        ("CapabilityHealth", health()),
        ("CapabilityToolSurface", tool_surface()),
        ("ChannelManifest", manifest(SchemaKind::ManifestChannel)),
        ("Channel", read_manifest(SchemaKind::ManifestChannel)),
        (
            "ChannelPut",
            with_optional(
                read_manifest(SchemaKind::ManifestChannel),
                "warnings",
                array(string()),
            ),
        ),
        (
            "ToolOutputRuleRead",
            extend(&tool_output_rule(), vec![("hits", integer())]),
        ),
        (
            "ToolOutputRulePut",
            extend(&tool_output_rule(), vec![("warnings", array(string()))]),
        ),
        ("Service", service()),
        ("SharedSecret", shared_secret()),
        ("UserSecretCount", user_secret_count()),
        ("ServiceToken", obj(vec![("token", string())])),
        (
            "ServiceTokenRotation",
            one_of(vec![
                obj(vec![("token", string())]),
                obj(vec![("rotated", boolean()), ("epoch", integer())]),
            ]),
        ),
        ("ChannelInstanceManifest", channel_instance_body()),
        ("ChannelInstance", channel_instance_read()),
        (
            "ChannelInstancePut",
            extend(
                &channel_instance_read(),
                vec![
                    ("credential", nullable(string())),
                    ("warnings", array(string())),
                ],
            ),
        ),
        (
            "ChannelToken",
            obj(vec![("token", string()), ("expires_at", ts())]),
        ),
        ("Budget", budget()),
        ("UsageAdminReport", usage_admin_report()),
        ("UsageCall", usage_call()),
        ("QuotaBucket", quota_bucket()),
        (
            "Conversation",
            obj(vec![
                ("id", uuid()),
                ("channel_instance", string()),
                ("ref", string()),
                ("user", nullable(r("UserRef"))),
                ("created_at", ts()),
                ("retention_hold", boolean()),
            ]),
        ),
        (
            "RetentionPreview",
            obj(vec![
                ("days", nullable(integer())),
                ("channel_instance", nullable(string())),
                ("total", integer()),
                ("held", integer()),
                ("would_delete", integer()),
                ("oldest_last_activity", ts_or_null()),
                ("newest_last_activity", ts_or_null()),
                ("upper_bound", boolean()),
            ]),
        ),
        ("VolumeClass", volume_class()),
        ("VolumeInstance", volume_instance()),
        ("VolumeOrphans", volume_orphans()),
        (
            "VolumeOrphansReleased",
            obj(vec![("released", boolean()), ("orphans", integer())]),
        ),
        ("Group", group()),
        (
            "GroupMember",
            obj(vec![("user", r("UserRef")), ("source", string())]),
        ),
    ];
    all.extend(task_tree_schemas().into_iter().chain(export_schemas()));
    all
}

/// The export item and its operator form.
fn export_schemas() -> Vec<(&'static str, Value)> {
    let operator = extend(
        &export_item(),
        vec![
            ("status", enum_of(&["uploading", "ready", "erasing"])),
            ("user", r("UserRef")),
        ],
    );
    vec![("ExportItem", export_item()), ("AdminExport", operator)]
}

/// The task tree view: the task, and each child with its run (a direct tool call's child has no progress keys).
fn task_tree_schemas() -> Vec<(&'static str, Value)> {
    vec![
        ("TaskTreeChild", tree_child_schema()),
        (
            "TaskTreeChildToolCall",
            without(&tree_child_schema(), &["progress", "progress_at"]),
        ),
        (
            "TaskTree",
            obj(vec![
                ("task", one_of(vec![r("Task"), r("TaskToolCall")])),
                (
                    "children",
                    array(one_of(vec![r("TaskTreeChild"), r("TaskTreeChildToolCall")])),
                ),
                ("truncated", boolean()),
            ]),
        ),
    ]
}

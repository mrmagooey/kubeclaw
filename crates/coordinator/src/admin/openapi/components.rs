//! The component schemas: the shared objects of the API, written once and referenced as `#/components/schemas/<Name>`.
//!
//! One component per object and per RESTRICTED VIEW of it (a view is a different projection, never "everything optional"): the approval
//! has the owner view, the owner's detail, the delegate's view; the run has an agent run and a tool call, each as a list item, a full view
//! and a delegate's view. Every object is closed (`additionalProperties: false`) except the documented open values.

use serde_json::{json, Map, Value};

use super::schema::*;

/// The payload of a `reset` frame.
pub fn reset_payload() -> Value {
    obj(vec![("reason", enum_of(&super::enums::reset_reasons()))])
}

fn user_ref() -> Value {
    obj(vec![
        ("id", uuid()),
        ("username", nullable(string())),
        ("integration", boolean()),
    ])
}

fn api_key_label() -> Value {
    obj(vec![("id", uuid()), ("name", string())])
}

fn agent_run_label() -> Value {
    obj(vec![
        ("id", uuid()),
        ("profile", string()),
        ("mode", enum_of(&["foreground", "background"])),
        ("api_key", nullable(r("ApiKeyLabel"))),
    ])
}

fn approval_source() -> Value {
    obj_opt(
        vec![(
            "kind",
            enum_of(&["capability", "registry", "sandbox", "agent", "gateway"]),
        )],
        vec![
            ("capability", string()),
            ("caller", string()),
            ("profile", string()),
            (
                "attachments",
                array(obj(vec![
                    ("name", nullable(string())),
                    ("mime", string()),
                    ("size", integer()),
                ])),
            ),
        ],
    )
}

fn approval_reason() -> Value {
    obj_opt(
        vec![(
            "kind",
            enum_of(&[
                "requires_approval",
                "approval_tools",
                "egress_profile",
                "sandbox_approval",
                "guard_ask",
                "link_device",
            ]),
        )],
        vec![
            ("guard", string()),
            ("message", string()),
            ("identity", string()),
        ],
    )
}

/// The keys every approval view of the OWNER carries (`ApprovalView`).
pub(super) fn approval_props() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("status", r("ApprovalStatus")),
        ("resolution", nullable(r("ApprovalResolution"))),
        ("tool", string()),
        ("source", r("ApprovalSource")),
        ("reasons", array(r("ApprovalReason"))),
        ("rewritten_by", nullable(string())),
        ("arguments_sha256", string()),
        ("turn_id", string()),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("created_at", ts()),
        ("expires_at", ts()),
        ("decided_at", ts_or_null()),
        ("rationale", nullable(string())),
        ("agent_run", nullable(r("ApprovalAgentRun"))),
        ("parked", boolean()),
        ("announced", boolean()),
        ("decided_by", nullable(r("UserRef"))),
        ("started_via", nullable(string())),
        ("parent_task", nullable(r("ApprovalParentTask"))),
    ]
}

/// The delegate's view of an approval: no `arguments_sha256` unless the delegate can decide, plus the owner as `user` and `can_decide`.
fn delegated_approval() -> Value {
    let mut props: Vec<(&str, Value)> = approval_props()
        .into_iter()
        .filter(|(k, _)| *k != "arguments_sha256")
        .collect();
    props.push(("user", r("UserRef")));
    props.push(("can_decide", boolean()));
    obj_opt(
        props,
        vec![("arguments", any()), ("arguments_sha256", string())],
    )
}

fn run_base() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("kind", enum_of(&["agent_run", "tool_call"])),
        ("user", r("UserRef")),
        ("status", r("RunStatus")),
        ("terminal", boolean()),
        ("created_at", ts()),
        ("started_at", ts_or_null()),
        ("ended_at", ts_or_null()),
        ("deadline_at", ts_or_null()),
        ("approvals", boolean()),
        ("api_key", nullable(r("ApiKeyLabel"))),
    ]
}

fn agent_run_item() -> Value {
    let mut p = run_base();
    p.extend([
        ("profile", string()),
        ("iterations", integer()),
        ("tool_calls", integer()),
        ("model_calls", integer()),
        ("input_tokens", integer()),
        ("output_tokens", integer()),
        ("approval_count", integer()),
        ("is_error", nullable(boolean())),
    ]);
    obj(p)
}

fn tool_call_item() -> Value {
    let mut p = run_base();
    p.push(("tool", nullable(string())));
    // A task-bound call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the bound task and the subject's id; `null` when unbound.
    p.push((
        "bound_task",
        nullable(obj(vec![
            ("capability", string()),
            ("external_id", string()),
        ])),
    ));
    p.push(("subject", nullable(obj(vec![("id", uuid())]))));
    obj(p)
}

fn session_credential() -> Value {
    obj(vec![
        ("kind", enum_of(&["session", "api_key"])),
        ("id", nullable(uuid())),
        ("name", nullable(string())),
        ("approvals", nullable(boolean())),
        ("tools", nullable(array(string()))),
        ("created_at", ts()),
    ])
}

fn features() -> Value {
    let keys = [
        "agent_run_api",
        "tool_call_api",
        "run_events",
        "activity",
        "delegated_access",
        "local_login",
        "oidc_login",
    ];
    let mut v = map_of(boolean());
    v["required"] = json!(keys);
    v
}

fn session_base() -> Vec<(&'static str, Value)> {
    vec![
        ("user", r("UserRef")),
        ("credential", r("SessionCredential")),
        ("expires_at", ts_or_null()),
        ("features", r("Features")),
        ("version", string()),
    ]
}

fn session() -> Value {
    let mut p = session_base();
    p.push(("is_operator", boolean()));
    p.push(("permissions", array(r("Permission"))));
    one_of(vec![obj(p), obj(session_base())])
}

fn key_props() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("name", string()),
        ("prefix", string()),
        ("created_at", ts()),
        ("expires_at", ts_or_null()),
    ]
}

fn api_key() -> Value {
    let mut p = key_props();
    p.extend([
        ("last_used_at", ts_or_null()),
        ("revoked_at", ts_or_null()),
        ("approvals", boolean()),
        ("tools", nullable(array(string()))),
    ]);
    obj(p)
}

fn api_key_created() -> Value {
    let mut p = key_props();
    p.extend([
        ("key", string()),
        ("approvals", boolean()),
        ("tools", nullable(array(string()))),
    ]);
    obj(p)
}

fn grant_props() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("delegate", r("UserRef")),
        ("target", r("UserRef")),
        ("scopes", array(r("Scope"))),
        ("reason", string()),
        ("granted_by", r("UserRef")),
        ("created_at", ts()),
        ("expires_at", ts_or_null()),
        ("revoked_at", ts_or_null()),
        ("active", boolean()),
    ]
}

fn access_grant() -> Value {
    let mut p = grant_props();
    p.push(("grantor_qualifies", boolean()));
    obj(p)
}

/// The grant as its TARGET sees it: no `target`, `granted_by` or `grantor_qualifies`.
fn access_grant_target_view() -> Value {
    without(&obj(grant_props()), &["target", "granted_by"])
}

fn audit_row() -> Value {
    obj(vec![
        ("id", integer()),
        ("user", nullable(r("UserRef"))),
        ("resource", string()),
        ("verb", enum_of(&super::enums::verbs())),
        ("verdict", enum_of(&["allow", "deny"])),
        ("reason", string()),
        ("turn_id", nullable(string())),
        ("via", nullable(string())),
        ("rationale", nullable(string())),
        ("agent_run_id", nullable(string())),
        ("created_at", ts()),
    ])
}

fn egress_event() -> Value {
    obj(vec![
        ("id", integer()),
        ("source", enum_of(&["broker", "cni"])),
        ("scope", string()),
        ("entry", string()),
        ("dest", string()),
        ("reason", string()),
        ("workload", nullable(string())),
        ("user", nullable(r("UserRef"))),
        ("job_id", nullable(string())),
        ("turn_id", nullable(string())),
        ("call_id", nullable(string())),
        ("tool", nullable(string())),
        ("task_id", nullable(string())),
        ("agent_run_id", nullable(string())),
        ("count", integer()),
        ("first_seen", ts()),
        ("last_seen", ts()),
    ])
}

fn usage_row() -> Value {
    obj(vec![
        ("key", string()),
        ("tokens", integer()),
        ("input_tokens", integer()),
        ("cache_creation_tokens", integer()),
        ("cache_read_tokens", integer()),
        ("output_tokens", integer()),
        ("cost_usd", string()),
        ("calls", integer()),
        ("unpriced_calls", integer()),
    ])
}

pub fn date() -> Value {
    json!({ "type": "string", "pattern": r"^\d{4}-\d{2}-\d{2}$" })
}

fn usage_report() -> Value {
    obj(vec![
        ("user", r("UserRef")),
        ("from_date", date()),
        ("to_date", date()),
        ("by_model", array(r("UsageRow"))),
        ("by_day", array(r("UsageRow"))),
    ])
}

fn activity_turn() -> Value {
    obj(vec![
        ("id", string()),
        ("kind", enum_of(&super::enums::entry_kinds())),
        ("parent_turn_id", nullable(string())),
        ("run", nullable(r("ActivityRun"))),
        ("channel_instance", string()),
        ("conversation_id", uuid()),
        ("conversation_ref", string()),
        (
            "conversation_kind",
            enum_of(&super::enums::conversation_kinds()),
        ),
        ("user", r("UserRef")),
        ("model", nullable(string())),
        ("status", enum_of(&["running", "ended"])),
        (
            "outcome",
            nullable(enum_of(&[
                "completed",
                "failed",
                "refused",
                "cancelled",
                "timed_out",
            ])),
        ),
        ("started_at", ts()),
        ("ended_at", ts_or_null()),
        ("model_calls", nullable(integer())),
        ("input_tokens", nullable(integer())),
        ("output_tokens", nullable(integer())),
        ("context_window_tokens", nullable(integer())),
        ("last_input_tokens", nullable(integer())),
        ("open_tools", nullable(integer())),
        ("pending_approvals", nullable(integer())),
        ("dropped", nullable(integer())),
        ("level", enum_of(&super::enums::levels())),
    ])
}

fn activity_run() -> Value {
    obj(vec![
        ("id", uuid()),
        ("profile", string()),
        ("mode", enum_of(&["foreground", "background"])),
    ])
}

/// One variant of the activity event union: the common keys, the `kind` constant, the kind's own keys.
fn event(kind: &str, required: Vec<(&str, Value)>, optional: Vec<(&str, Value)>) -> Value {
    let mut req = vec![
        ("id", string()),
        ("turn_id", string()),
        ("at", ts()),
        ("kind", constant(kind)),
    ];
    req.extend(required);
    let mut opt = vec![("run_id", uuid()), ("detail_dropped", boolean())];
    opt.extend(optional);
    obj_opt(req, opt)
}

fn activity_event() -> Value {
    let approval_ref = |status: Value, extra: Vec<(&str, Value)>| {
        let mut req = vec![("tool", string()), ("status", status)];
        req.extend(extra);
        obj_opt(req, vec![("id", uuid())])
    };
    one_of(vec![
        event("turn.started", vec![("turn", r("ActivityTurn"))], vec![]),
        event(
            "turn.ended",
            vec![
                ("outcome", string()),
                ("ended_at", ts()),
                ("model_calls", integer()),
                ("input_tokens", integer()),
                ("output_tokens", integer()),
            ],
            vec![],
        ),
        event(
            "model.started",
            vec![("model_call", integer()), ("model", string())],
            vec![],
        ),
        event(
            "model.finished",
            vec![
                ("model_call", integer()),
                ("input_tokens", nullable(integer())),
                ("output_tokens", nullable(integer())),
                ("stop_reason", nullable(string())),
            ],
            vec![],
        ),
        event(
            "tool.started",
            vec![
                ("call_id", string()),
                ("call_index", nullable(integer())),
                ("tool", string()),
            ],
            vec![
                (
                    "via",
                    json!({ "type": "string", "description": "The capability that made a nested gateway call. Absent on model-initiated calls; calls under a service-mode delegation, or a task-mode delegation without a turn id, publish no activity events." }),
                ),
                ("rationale", nullable(string())),
                ("arguments_json", string()),
                ("arguments_truncated", boolean()),
            ],
        ),
        event(
            "tool.finished",
            vec![
                ("call_id", string()),
                ("call_index", nullable(integer())),
                ("tool", string()),
                ("ok", boolean()),
                (
                    "code",
                    nullable(
                        json!({ "type": "string", "description": "Open-ended: a failure code for a model-initiated tool call; the gateway outcome (`callee_error`, `cancelled`, `guard_refused`, `approval_required`, or a gateway reason code) for a nested call." }),
                    ),
                ),
                ("refused_by", nullable(enum_of(&super::enums::refused_by()))),
                ("filtered", enum_of(&super::enums::filtered())),
            ],
            vec![
                (
                    "via",
                    json!({ "type": "string", "description": "As on `tool.started`." }),
                ),
                (
                    "egress_denied",
                    json!({
                        "type": "object",
                        "description": "Present only on a failed tool Job the egress broker refused connections for, at both levels: the count of refusals and at most five items, most refused first (`dest` at detail level only). `items` is empty when only the folded row exists. Not tool output; never a principal.",
                        "required": ["count", "items"],
                        "properties": {
                            "count": { "type": "integer" },
                            "items": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "required": ["reason", "source"],
                                    "properties": {
                                        "dest": { "type": "string", "description": "Detail level only (it derives from the model's arguments): `host:port` as the broker saw it; render as clipped text." },
                                        "reason": { "type": "string", "description": "The broker's refusal reason (open-ended string)." },
                                        "source": { "type": "string", "description": "`broker` or `cni`." }
                                    }
                                }
                            }
                        }
                    }),
                ),
                ("result_text", string()),
                ("result_truncated", boolean()),
            ],
        ),
        event(
            "approval.created",
            vec![(
                "approval",
                approval_ref(
                    constant("pending"),
                    vec![("expires_at", ts()), ("parked", boolean())],
                ),
            )],
            vec![],
        ),
        event(
            "approval.resolved",
            vec![(
                "approval",
                approval_ref(
                    r("ApprovalStatus"),
                    vec![("resolution", nullable(r("ApprovalResolution")))],
                ),
            )],
            vec![],
        ),
        event(
            "run.started",
            vec![
                ("run", r("ActivityRun")),
                ("parent_run_id", nullable(uuid())),
            ],
            vec![],
        ),
        event(
            "run.ended",
            vec![
                ("status", r("RunStatus")),
                ("model_calls", integer()),
                ("tool_calls", integer()),
                ("input_tokens", integer()),
                ("output_tokens", integer()),
            ],
            vec![],
        ),
        event(
            "task.started",
            vec![
                ("task_id", uuid()),
                ("source", enum_of(&["agent", "job", "capability"])),
                ("tool", nullable(string())),
            ],
            vec![],
        ),
        event(
            "task.settled",
            vec![
                ("task_id", uuid()),
                ("status", enum_of(&super::enums::task_statuses())),
            ],
            vec![],
        ),
    ])
}

/// The delegated form of an activity event or turn: the owner as `user`.
fn with_user(base: &Value) -> Value {
    one_of(
        base["oneOf"]
            .as_array()
            .map(|vs| {
                vs.iter()
                    .map(|v| extend_optional(v, "user", r("UserRef")))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn extend_optional(v: &Value, key: &str, schema: Value) -> Value {
    let mut out = v.clone();
    out["properties"][key] = schema;
    out
}

/// Every component schema, by name (built once per process).
pub fn schemas() -> &'static Map<String, Value> {
    static SCHEMAS: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(build_schemas)
}

fn build_schemas() -> Map<String, Value> {
    let mut m = Map::new();
    let mut put = |name: &str, v: Value| {
        m.insert(name.to_string(), v);
    };
    put(
        "Timestamp",
        json!({ "type": "string", "pattern": r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$", "description": "RFC 3339 UTC, millisecond precision (convention 9)." }),
    );
    put("Error", {
        let mut e = open_obj(vec![("code", string()), ("message", string())]);
        e["properties"]["field"] = string();
        e["description"] = json!("The error envelope (convention 4). `code` is stable snake_case with one status per code; further members (`state`, `loops`, ...) may appear.");
        e
    });
    put("UserRef", user_ref());
    put("ApiKeyLabel", api_key_label());
    put("ApprovalStatus", {
        let mut e = enum_of(&super::enums::approval_statuses());
        e["description"] = json!("`refused` occurs on the operator surface only: a capability run's park that was refused at the gate (never pending, never decided by a person). The owner and delegated routes never serve such a request.");
        e
    });
    put("ApprovalResolution", enum_of(&super::enums::resolutions()));
    put("ApprovalSource", approval_source());
    put("ApprovalReason", approval_reason());
    put("ApprovalAgentRun", agent_run_label());
    put(
        "ApprovalParentTask",
        obj(vec![("id", uuid()), ("external_id", string())]),
    );
    put(
        "NoticeGrant",
        obj(vec![
            ("capability", string()),
            ("channel_instance", string()),
            ("conversation_ref", string()),
            ("created_at", ts()),
            ("expires_at", ts()),
        ]),
    );
    put("Approval", obj(approval_props()));
    put(
        "ApprovalDetail",
        obj_opt(approval_props(), vec![("arguments", any())]),
    );
    put(
        "ApprovalRedacted",
        without(&obj(approval_props()), &["arguments_sha256"]),
    );
    put("DelegatedApproval", delegated_approval());
    put("RunStatus", enum_of(&super::enums::run_statuses()));
    put("AgentRunItem", agent_run_item());
    let full = extend(
        &agent_run_item(),
        vec![
            ("task", string()),
            ("pending_approval_id", nullable(uuid())),
            ("last_approval", last_approval()),
            ("result", nullable(string())),
            ("result_source", nullable(enum_of(&["task", "preview"]))),
        ],
    );
    put(
        "DelegatedAgentRun",
        without(&full, &["pending_approval_id", "last_approval"]),
    );
    put("AgentRun", full);
    put("ToolCallItem", tool_call_item());
    put(
        "ToolCall",
        extend(
            &tool_call_item(),
            vec![
                ("arguments", any()),
                ("pending_approval_id", nullable(uuid())),
                ("last_approval", last_approval()),
                ("job_name", nullable(string())),
                ("is_error", nullable(boolean())),
                ("result", nullable(string())),
                ("truncated", boolean()),
            ],
        ),
    );
    put(
        "Permission",
        obj(vec![
            ("resource", string()),
            ("verb", enum_of(&super::enums::verbs())),
        ]),
    );
    put("SessionCredential", session_credential());
    put("Features", features());
    put("Session", session());
    put("Scope", enum_of(&super::enums::scopes()));
    put("ApiKey", api_key());
    put("ApiKeyCreated", api_key_created());
    put("AccessGrant", access_grant());
    put("AccessGrantTargetView", access_grant_target_view());
    put("AuditRow", audit_row());
    put("EgressEvent", egress_event());
    put("UsageRow", usage_row());
    put("UsageReport", usage_report());
    put("ActivityRun", activity_run());
    put("ActivityTurn", activity_turn());
    put("ActivityEvent", activity_event());
    put("DelegatedActivityEvent", with_user(&activity_event()));
    put("ResetPayload", reset_payload());
    for (name, schema) in super::components_admin::schemas() {
        m.insert(name.to_string(), schema);
    }
    m
}

/// The security schemes and their description (one bearer scheme, two credential kinds).
pub fn security_schemes() -> Value {
    json!({
        "bearer": {
            "type": "http",
            "scheme": "bearer",
            "description": "`Authorization: Bearer <token>`. The token is a login session token (`POST /v1/session`, one hour, ended by logout or a password change) or an API key (`kcak_...`, `POST /v1/api-keys`). An API key authenticates as its user with exactly that user's grants; a key created with `approvals: true` may also use the approvals routes, a key created with `tools` reaches only `/v1/tool-calls*`, `GET /v1/session`, `GET /v1/tools` and this document. Routes marked session-only answer `403 session_required` to a key. The listener sets and reads no cookie."
        }
    })
}

/// `last_approval` of a run view: the run's most recent approval request that is no longer pending, or `null`.
fn last_approval() -> Value {
    nullable(obj(vec![
        ("id", uuid()),
        (
            "outcome",
            enum_of(&["approved", "denied", "expired", "cancelled", "refused"]),
        ),
        ("decided_at", ts()),
    ]))
}

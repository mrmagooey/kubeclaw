//! One rendering of a run (programme spec convention 8, finding C-25). Every run object on `/v1/agent-runs*`, `/v1/tool-calls*`,
//! `/admin/agent-runs*` and `/v1/delegated/runs*` starts from [`base`]; a route adds the keys of its kind and view, and a restricted view
//! (a list item, a delegate's view) OMITS keys, it never renames or retypes one.
//!
//! The keys of every run object ([`COMMON_KEYS`]): `id`, `kind` (`agent_run` | `tool_call`), `user`, `status`, `terminal`, the instants,
//! `approvals` (bool: the run may park on approvals) and `api_key`. An agent run adds [`agent_counters`] (`approval_count` is how often it
//! parked). The stored columns keep their names (`agent_run.approvals` is the count, `approval_reachable` the flag): only these keys move.

use kubeclaw_store::agent_run::{ApiRun, RunRow, RunStatus, TOOL_CALL_PROFILE};
use serde_json::{json, Map, Value};

use super::timefmt;

/// The keys present on every run object, whatever the route (the test pins them).
pub const COMMON_KEYS: &[&str] = &[
    "id",
    "kind",
    "user",
    "status",
    "terminal",
    "created_at",
    "started_at",
    "ended_at",
    "deadline_at",
    "approvals",
    "api_key",
];

/// The keys [`agent_counters`] adds for an agent run (the tests pin the key sets of every view against these).
pub const AGENT_KEYS: &[&str] = &[
    "profile",
    "iterations",
    "tool_calls",
    "model_calls",
    "input_tokens",
    "output_tokens",
    "approval_count",
    "is_error",
];

/// `tool_call` for a direct tool call (a run of the reserved profile), else `agent_run`.
pub(crate) fn kind(row: &RunRow) -> &'static str {
    if row.profile == TOOL_CALL_PROFILE {
        "tool_call"
    } else {
        "agent_run"
    }
}

/// Whether the run has reached a final status: the one function every view and the long-poll use.
pub(crate) fn is_terminal(row: &RunRow) -> bool {
    row.status().is_some_and(RunStatus::is_terminal)
}

/// `true` for a run that ended other than `completed`/`max_iterations`/`context_exhausted`, `null` while it has not ended.
pub(crate) fn is_error(row: &RunRow) -> Value {
    match row.status() {
        Some(s) if s.is_terminal() => json!(matches!(
            s,
            RunStatus::TimedOut | RunStatus::Cancelled | RunStatus::Failed
        )),
        _ => Value::Null,
    }
}

/// `{id, name}` of the API key that started the run, or `null` (a session start, or a run from before the key was recorded).
pub(crate) fn api_key(row: &RunRow) -> Value {
    match (&row.api_key_id, &row.api_key_name) {
        (Some(id), Some(name)) => json!({"id": id, "name": name}),
        _ => Value::Null,
    }
}

/// The keys of every run object. `user` is the run's owner as a user reference.
pub(crate) fn base(run: &ApiRun, user: &Value) -> Map<String, Value> {
    let r = &run.row;
    let Value::Object(map) = json!({
        "id": r.id,
        "kind": kind(r),
        "user": user,
        "status": r.status,
        "terminal": is_terminal(r),
        "created_at": timefmt::rfc3339(r.created_at),
        "started_at": timefmt::value(r.started_at),
        "ended_at": timefmt::value(r.ended_at),
        "deadline_at": timefmt::value(run.deadline_at),
        "approvals": r.approval_reachable,
        "api_key": api_key(r),
    }) else {
        unreachable!("a json object literal")
    };
    map
}

/// The keys an agent run adds to [`base`].
pub(crate) fn agent_counters(m: &mut Map<String, Value>, r: &RunRow) {
    for (k, v) in [
        ("profile", json!(r.profile)),
        ("iterations", json!(r.iterations)),
        ("tool_calls", json!(r.tool_calls)),
        ("model_calls", json!(r.model_calls)),
        ("input_tokens", json!(r.input_tokens)),
        ("output_tokens", json!(r.output_tokens)),
        ("approval_count", json!(r.approvals)),
        ("is_error", is_error(r)),
    ] {
        m.insert(k.to_string(), v);
    }
}

/// `last_approval` of a run view: `{id, outcome, decided_at}` of the run's most recent approval request that is no longer pending, or
/// `null` (the one rendering for every view that carries it).
pub(crate) fn last_approval_json(
    a: Option<&kubeclaw_store::approval_request::LastApproval>,
) -> Value {
    match a {
        Some(a) => {
            json!({"id": a.id, "outcome": a.outcome, "decided_at": timefmt::rfc3339(a.decided_at)})
        }
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_is_true_for_every_final_status_and_no_other() {
        for (status, terminal) in [
            (RunStatus::Pending, false),
            (RunStatus::Running, false),
            (RunStatus::Waiting, false),
            (RunStatus::Completed, true),
            (RunStatus::MaxIterations, true),
            (RunStatus::ContextExhausted, true),
            (RunStatus::TimedOut, true),
            (RunStatus::Cancelled, true),
            (RunStatus::Failed, true),
        ] {
            assert_eq!(status.is_terminal(), terminal, "{status:?}");
        }
    }
}

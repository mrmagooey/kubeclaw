//! The value lists of the closed enumerations of the schemas, built from the code's own lists (`ALL` next to each enum, each tied to an
//! exhaustive `match` by a unit test), so a new variant reaches the OpenAPI document by itself.
//!
//! Enumerations that stay literals at their schema, because no Rust enum (or no list of all its values) stands behind them: the user
//! `status` (a text column with a CHECK), the `subject_kind` of a role binding's `via` and of a binding, the audit `verdict` (`allow`/`deny`
//! strings of `authz_audit`), the run `mode` (`foreground`/`background`, a text column), the run `kind` (`agent_run`/`tool_call`, a label of
//! the view), a session `kind`, the approval `source.kind` and `reason.kind` (built inline where the approval is created), a turn
//! `outcome` and its `status`, a tool event `source` and `result_source`, the `sees` list of a delegated access, a schedule `status`,
//! a registry-surface `status` (`admitted`/`dropped`), the tool output rule `matcher.kind`, `action` and `rich` (validated as strings), a
//! volume instance `scope` and `status`, and the queue `status` (`running`/`queued`). Each is a closed set in the handler that emits it; a
//! traffic test fails on a value outside its schema.

use crate::activity::access::Level;
use crate::activity::event::{ConversationKind, EntryKind, RefusedBy};
use crate::admin::sse::ResetReason;
use crate::capability::health::Status as HealthStatus;
use crate::capability::tool_policy::DropReason;
use crate::quota::QuotaKind;
use crate::turn::approval::{ApprovalState, Resolution};
use kubeclaw_policy::{Outcome, Verb};
use kubeclaw_store::access_grant::ALL_SCOPES;
use kubeclaw_store::agent_profile::AgentMode;
use kubeclaw_store::agent_run::{RunStatus, StartedBy};
use kubeclaw_store::registration_policy::RegistrationMode;
use kubeclaw_store::secret_meta::SecretMode;
use kubeclaw_store::service::{ServiceScope, ServiceStatus};
use kubeclaw_store::task::{DeliveryStatus, ResultFiltered, TaskStatus};
use kubeclaw_store::usage::{GroupBy, Metric, Period, Source, SubjectKind};

pub fn approval_statuses() -> Vec<&'static str> {
    ApprovalState::ALL.iter().map(|v| v.as_str()).collect()
}
/// The `status` filter values of the owner and delegated lists: `refused` is the operator surface's alone.
pub fn user_approval_statuses() -> Vec<&'static str> {
    approval_statuses()
        .into_iter()
        .filter(|s| *s != "refused")
        .collect()
}
pub fn resolutions() -> Vec<&'static str> {
    Resolution::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn run_statuses() -> Vec<&'static str> {
    RunStatus::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn scopes() -> Vec<&'static str> {
    ALL_SCOPES.iter().map(|v| v.as_str()).collect()
}
pub fn reset_reasons() -> Vec<&'static str> {
    ResetReason::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn task_statuses() -> Vec<&'static str> {
    TaskStatus::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn delivery_statuses() -> Vec<&'static str> {
    DeliveryStatus::ALL.iter().map(|v| v.as_str()).collect()
}
/// What the output rules did to a result (`none`, `redacted`, `withheld`): the stored and the in-flight enum agree (a test pins it).
pub fn filtered() -> Vec<&'static str> {
    ResultFiltered::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn usage_sources() -> Vec<&'static str> {
    Source::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn group_bys() -> Vec<&'static str> {
    GroupBy::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn metrics() -> Vec<&'static str> {
    Metric::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn periods() -> Vec<&'static str> {
    Period::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn budget_subject_kinds() -> Vec<&'static str> {
    SubjectKind::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn agent_modes() -> Vec<&'static str> {
    AgentMode::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn started_by() -> Vec<&'static str> {
    StartedBy::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn service_scopes() -> Vec<&'static str> {
    ServiceScope::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn service_statuses() -> Vec<&'static str> {
    ServiceStatus::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn secret_modes() -> Vec<&'static str> {
    SecretMode::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn registration_modes() -> Vec<&'static str> {
    RegistrationMode::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn verbs() -> Vec<&'static str> {
    Verb::ALL
        .iter()
        .map(|v| crate::admin::escalation::verb_str(*v))
        .collect()
}
pub fn access_reasons() -> Vec<&'static str> {
    Outcome::ALL.iter().map(|v| v.as_code()).collect()
}
pub fn quota_kinds() -> Vec<&'static str> {
    QuotaKind::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn drop_reasons() -> Vec<&'static str> {
    DropReason::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn health_statuses() -> Vec<&'static str> {
    HealthStatus::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn refused_by() -> Vec<&'static str> {
    RefusedBy::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn entry_kinds() -> Vec<&'static str> {
    EntryKind::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn conversation_kinds() -> Vec<&'static str> {
    ConversationKind::ALL.iter().map(|v| v.as_str()).collect()
}
pub fn levels() -> Vec<&'static str> {
    Level::ALL.iter().map(|v| v.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_rules::Filtered;

    #[test]
    fn the_stored_and_the_live_filter_enums_agree() {
        let live: Vec<&str> = Filtered::ALL.iter().map(|v| v.as_str()).collect();
        assert_eq!(live, filtered());
    }
}

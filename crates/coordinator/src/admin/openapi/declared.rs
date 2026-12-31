//! The declarations of every documented route, collected from the route modules.

use std::sync::OnceLock;

use super::super::{
    access_grant_routes, activity_api, agent_routes, agent_run_api, api_key_routes, approval_api,
    approval_routes, audit_export, audit_routes, binding_routes, channel_instance_routes,
    channel_token_routes, conversation_routes, delegated_activity, delegated_api,
    delegated_approvals, delegated_audit, delegated_runs, discovery_routes, egress_routes,
    export_routes, group_routes, identity_routes, notice_grant_routes, permissions_routes,
    quota_routes, registration_routes, registry_routes, retention_routes, role_routes, run_events,
    sandbox_routes, schedule_routes, secret_routes, service_routes, service_token_routes,
    session_routes, task_routes, tool_call_api, tool_output_rule_routes, tool_surface_routes,
    turn_routes, usage_routes, user_routes, volume_routes, watchers_routes,
};
use super::RouteDoc;

pub fn declared() -> &'static [RouteDoc] {
    static DOCS: OnceLock<Vec<RouteDoc>> = OnceLock::new();
    DOCS.get_or_init(|| {
        let mut docs = Vec::new();
        docs.extend(session_routes::api());
        docs.extend(api_key_routes::api());
        docs.extend(delegated_api::api());
        docs.extend(discovery_routes::api());
        docs.extend(approval_api::api());
        docs.extend(approval_api::stream_api());
        docs.extend(notice_grant_routes::api());
        docs.extend(activity_api::api());
        docs.extend(activity_api::stream_api());
        docs.extend(agent_run_api::api());
        docs.extend(tool_call_api::api());
        docs.extend(run_events::api());
        docs.extend(delegated_activity::api());
        docs.extend(delegated_approvals::api());
        docs.extend(delegated_approvals::stream_api());
        docs.extend(delegated_audit::api());
        docs.extend(delegated_runs::api());
        docs.extend(user_routes::api());
        docs.extend(registration_routes::api());
        docs.extend(identity_routes::api());
        docs.extend(role_routes::api());
        docs.extend(binding_routes::api());
        docs.extend(group_routes::api());
        docs.extend(api_key_routes::operator_api());
        docs.extend(access_grant_routes::api());
        docs.extend(permissions_routes::api());
        docs.extend(watchers_routes::api());
        docs.extend(approval_routes::api());
        docs.extend(agent_routes::api());
        docs.extend(task_routes::api());
        docs.extend(turn_routes::api());
        docs.extend(schedule_routes::api());
        docs.extend(registry_routes::api());
        docs.extend(tool_surface_routes::api());
        docs.extend(sandbox_routes::api());
        docs.extend(tool_output_rule_routes::api());
        docs.extend(service_routes::api());
        docs.extend(secret_routes::api());
        docs.extend(service_token_routes::api());
        docs.extend(channel_instance_routes::api());
        docs.extend(channel_token_routes::api());
        docs.extend(usage_routes::api());
        docs.extend(quota_routes::api());
        docs.extend(audit_routes::api());
        docs.extend(egress_routes::api());
        docs.extend(audit_export::api());
        docs.extend(conversation_routes::api());
        docs.extend(retention_routes::api());
        docs.extend(volume_routes::api());
        docs.extend(export_routes::api());
        docs.extend(super::serve::api());
        docs.push(crate::net::healthz_doc());
        docs
    })
}

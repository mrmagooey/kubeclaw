//! Opt-in Prometheus endpoint (docs/specs/2026-11-23-v2-metrics-endpoint.md). `KUBECLAW_METRICS_BIND` starts a plain-HTTP,
//! unauthenticated listener serving exactly `GET /metrics`; its security basis is the coordinator's default-deny ingress
//! NetworkPolicy. Counters only, no request body is read.

use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;

const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// The exposed families: the subagent run metrics (run, resume, compaction and approval counters), the output-truncation counter and
/// `kubeclaw_reply_summary_total`, `kubeclaw_sandbox_exec_total`, the warm sandbox families the managed volume families, the activity hub counters, the egress profile reload families and the background loop families.
pub fn render_all() -> String {
    let mut out = crate::turn::agent::run_metrics::render();
    out.push_str(&crate::turn::render_output_truncations());
    out.push_str(&crate::turn::render_reply_summaries());
    out.push_str(&crate::turn::sandbox::render());
    out.push_str(&crate::turn::volume::render());
    out.push_str(&crate::activity::render());
    out.push_str(&crate::output_rules::metrics::render());
    crate::egress_reload::render(&mut out);
    crate::supervise::render(&mut out);
    crate::singleton::render(&mut out);
    crate::leader::render(&mut out);
    crate::signal_bus::render(&mut out);
    crate::db_metrics::render(&mut out);
    crate::outbox_metrics::render(&mut out);
    crate::retention::render(&mut out);
    crate::self_erase::render(&mut out);
    crate::capability::metrics::render(&mut out);
    crate::target_scope_metrics::render(&mut out);
    crate::schema_guard::render(&mut out);
    crate::oidc_issuer::render(&mut out);
    crate::channel::render_override_groups_dropped(&mut out);
    crate::turn::hook_frame::render(&mut out);
    crate::turn::speaker::render(&mut out);
    crate::identity_link::render_refused(&mut out);
    crate::admin::approval_api::render_decisions_refused(&mut out);
    crate::jobs::k8s::render_policy_metrics(&mut out);
    crate::usage::render(&mut out);
    crate::task_budget::render(&mut out);
    crate::task::cap_notice::render(&mut out);
    crate::turn::metrics::render(&mut out);
    crate::gateway::metrics::render(&mut out);
    crate::gateway::notices::render(&mut out);
    crate::export::metrics::render(&mut out);
    out
}

/// `any`, not `get`: axum's `get` also answers HEAD, and HEAD must be 405 here like every non-GET method.
async fn metrics(method: Method) -> Response {
    if method != Method::GET {
        let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET"));
        return r;
    }
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        render_all(),
    )
        .into_response()
}

/// `/metrics` only; every other path is 404 (no `/healthz`: this listener is not a readiness signal).
pub fn router() -> Router {
    Router::new().route("/metrics", any(metrics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_contains_all_families_with_help_and_type() {
        let text = render_all();
        for (name, kind) in [
            ("kubeclaw_agent_runs_total", "counter"),
            ("kubeclaw_agent_run_seconds", "summary"),
            ("kubeclaw_agent_tokens_total", "counter"),
            ("kubeclaw_agent_run_resumes_total", "counter"),
            ("kubeclaw_agent_run_compactions_total", "counter"),
            ("kubeclaw_agent_run_approvals_total", "counter"),
            ("kubeclaw_agent_api_runs_total", "counter"),
            ("kubeclaw_turn_output_truncated_total", "counter"),
            ("kubeclaw_reply_summary_total", "counter"),
            ("kubeclaw_reply_summary_store_failures_total", "counter"),
            ("kubeclaw_sandbox_exec_total", "counter"),
            ("kubeclaw_sandbox_warm_starts_total", "counter"),
            ("kubeclaw_sandbox_warm_stops_total", "counter"),
            ("kubeclaw_sandbox_warm_waits_total", "counter"),
            ("kubeclaw_sandbox_warm_wait_seconds_total", "counter"),
            ("kubeclaw_sandbox_warm_active", "gauge"),
            ("kubeclaw_volume_created_total", "counter"),
            ("kubeclaw_volume_deleted_total", "counter"),
            ("kubeclaw_volume_busy_total", "counter"),
            ("kubeclaw_volume_delete_failures_total", "counter"),
            ("kubeclaw_volume_active", "gauge"),
            ("kubeclaw_volume_orphan_sweep_held", "gauge"),
            ("kubeclaw_activity_events_total", "counter"),
            ("kubeclaw_activity_entries_over_cap_total", "counter"),
            ("kubeclaw_tool_output_rule_hits_total", "counter"),
            ("kubeclaw_tool_output_scan_overruns_total", "counter"),
            ("kubeclaw_tool_output_rule_build_errors_total", "counter"),
            ("kubeclaw_egress_profile_reloads_total", "counter"),
            ("kubeclaw_egress_profile_file_rejected", "gauge"),
            ("kubeclaw_export_files_total", "counter"),
            ("kubeclaw_export_bytes_total", "counter"),
            ("kubeclaw_export_move_seconds", "histogram"),
            ("kubeclaw_export_stored_bytes", "gauge"),
            ("kubeclaw_export_objects", "gauge"),
            ("kubeclaw_export_sweep_deleted_total", "counter"),
            ("kubeclaw_export_sweep_failures_total", "counter"),
            ("kubeclaw_export_sweep_backed_off", "gauge"),
            ("kubeclaw_export_reads_total", "counter"),
            ("kubeclaw_export_storage_available", "gauge"),
            ("kubeclaw_loop_passes_total", "counter"),
            ("kubeclaw_loop_last_success_timestamp_seconds", "gauge"),
            ("kubeclaw_loop_running", "gauge"),
            ("kubeclaw_coordinator_singleton_held", "gauge"),
            ("kubeclaw_coordinator_leader", "gauge"),
            ("kubeclaw_signal_bus_reconnects_total", "counter"),
            ("kubeclaw_signal_bus_connected", "gauge"),
            ("kubeclaw_signal_bus_probe_failures_total", "counter"),
            ("kubeclaw_signal_bus_probe_send_failures_total", "counter"),
            ("kubeclaw_signal_bus_probe_roundtrip_seconds", "gauge"),
            ("kubeclaw_outbox_backlog", "gauge"),
            ("kubeclaw_outbox_oldest_age_seconds", "gauge"),
            ("kubeclaw_outbox_gave_up", "gauge"),
            ("kubeclaw_outbox_gave_up_total", "counter"),
            ("kubeclaw_channel_frames_waiting", "gauge"),
            ("kubeclaw_channel_frames_oldest_age_seconds", "gauge"),
            ("kubeclaw_retention_deleted_total", "counter"),
            ("kubeclaw_channel_oidc_override_refused_total", "counter"),
            ("kubeclaw_oidc_override_groups_dropped_total", "counter"),
            ("kubeclaw_hook_context_framed_total", "counter"),
            ("kubeclaw_speaker_labelled_turns_total", "counter"),
            ("kubeclaw_speaker_history_reads_total", "counter"),
            ("kubeclaw_link_device_refused_total", "counter"),
            ("kubeclaw_approval_decisions_refused_total", "counter"),
            ("kubeclaw_turns_total", "counter"),
            ("kubeclaw_turns_recovered_total", "counter"),
            ("kubeclaw_turn_resumes_total", "counter"),
            ("kubeclaw_turn_rows_unfinished", "gauge"),
            ("kubeclaw_turn_seconds", "histogram"),
            ("kubeclaw_egress_tag_wait_seconds", "histogram"),
            ("kubeclaw_llm_requests_total", "counter"),
            ("kubeclaw_llm_request_seconds", "histogram"),
            ("kubeclaw_tool_call_seconds", "histogram"),
            ("kubeclaw_llm_fallbacks_total", "counter"),
            ("kubeclaw_llm_tokens_total", "counter"),
            ("kubeclaw_llm_cost_microusd_total", "counter"),
            ("kubeclaw_llm_calls_total", "counter"),
            ("kubeclaw_budget_refusals_total", "counter"),
            ("kubeclaw_usage_write_failures_total", "counter"),
            ("kubeclaw_budget_check_failures_total", "counter"),
            ("kubeclaw_llm_usage_unmeasured_total", "counter"),
            ("kubeclaw_task_budget_record_failures_total", "counter"),
            ("kubeclaw_task_budget_refusals_total", "counter"),
            ("kubeclaw_capability_cancel_notices_total", "counter"),
            ("kubeclaw_capability_call_timeouts_total", "counter"),
            ("kubeclaw_capability_schema_unvalidated_total", "counter"),
            ("kubeclaw_capability_progress_total", "counter"),
            ("kubeclaw_gateway_requests_total", "counter"),
            ("kubeclaw_gateway_request_seconds", "histogram"),
            ("kubeclaw_gateway_in_flight", "gauge"),
            ("kubeclaw_gateway_tool_calls_total", "counter"),
            ("kubeclaw_gateway_tool_call_seconds", "histogram"),
            ("kubeclaw_gateway_forwarded_total", "counter"),
            ("kubeclaw_gateway_not_owner_total", "counter"),
            ("kubeclaw_admin_forwarded_total", "counter"),
            ("kubeclaw_peer_reachable", "gauge"),
            ("kubeclaw_task_network_policy_ops_total", "counter"),
            ("kubeclaw_task_network_policies_active", "gauge"),
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "{name}: {text}");
            assert!(text.contains(&format!("# TYPE {name} {kind}\n")), "{name}: {text}");
        }
        assert!(text.contains("\nkubeclaw_turn_output_truncated_total "), "{text}");
        let mut typed: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("# TYPE ")).filter_map(|l| l.split(' ').next()).collect();
        let n = typed.len();
        typed.sort_unstable();
        typed.dedup();
        assert_eq!(typed.len(), n, "a family is rendered twice: {text}");
    }
}

//! Gateway metrics (spec 2026-12-07 C2-5): five hand-rolled Prometheus families, process-global.
//! Labels are fixed words or registry-bounded capability names; never a user, a rule or an argument.
//!
//! - `kubeclaw_gateway_requests_total{route,outcome}` and `kubeclaw_gateway_request_seconds{route}`:
//!   one observation per routed request, made by the `router()` middleware (`record_request`).
//! - `kubeclaw_gateway_in_flight{pool}`: requests holding a gateway permit, by pool (`pre_auth`, `llm`, `mcp`, `mcp_nested`, `other`, `egress`, `broker_jobs`).
//! - `kubeclaw_gateway_tool_calls_total{capability,outcome}` and `kubeclaw_gateway_tool_call_seconds{capability}`:
//!   one observation per `/mcp tools/call` exit from the check phase on (`record_tool_call`, called once per call from `gateway::mcp`).
//!
//! - `kubeclaw_gateway_listing_total{result}`: one count per cached callee listing, `hit`, `miss` or `failed` (D2).
//! - `kubeclaw_gateway_nested_result_notices_dropped_total`: one count per notice an `on_tool_result` guard attached to a nested
//!   `/mcp` result; a nested result has no user turn to carry it, so it is dropped (never delivered or logged with its text).
//!
//! `outcome` is a `Reason::code()` (including `outside_run_scope` and `outside_key_scope`) or one of `ok`, `callee_error`, `cancelled` (the turn or task ended), `client_cancelled` (the caller sent `notifications/cancelled`), `capability_unavailable`,
//! `tool_unknown`, `tool_unverified`, `deadline` (no time left after the guards), `timed_out` (the dial did not answer in time), `invalid_arguments`, `already_finished` (a second finish on the task self route), plus `method_not_found` / `invalid_request` (a JSON-RPC error answer on `/mcp`)
//! and `client_closed` (request dropped before its response head).
//! Outcome and latency are taken at the response head; the in-flight gauge covers a stream's lifetime.

use kubeclaw_metrics::{CounterVec, GaugeHandle, GaugeVec, HistogramVec};
use std::time::Duration;

/// Same shape as `kubeclaw_turn_seconds`, starting lower: a gateway request is usually much shorter than a turn.
const BUCKETS: &[f64] = &[
    0.01, 0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// The `route` label values.
pub const ROUTES: [&str; 13] = [
    "egress_events",
    "broker_jobs",
    "mcp",
    "messages",
    "chat",
    "embeddings",
    "attachments",
    "exchange",
    "tasks",
    "task_self",
    "agent_runs",
    "notices",
    "exports",
];

/// Response extension a handler (or `Reason::render`) sets: the request's outcome for the metrics middleware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayOutcome(pub &'static str);

static REQUESTS: CounterVec = CounterVec::new(
    "kubeclaw_gateway_requests_total",
    "Workload gateway requests by route (mcp, messages, chat, embeddings, attachments, exchange, tasks, task_self, agent_runs, notices, exports) and outcome (ok, the refusal's wire code, method_not_found or invalid_request for a JSON-RPC error answer on mcp, already_finished for a second finish on a task's self route, egress_busy when the egress event write lock stayed busy (503), or client_closed when the request was dropped before a response head); the outcome reflects the response head only, so a stream that fails later still counts by its head status.",
    &["route", "outcome"],
);
static REQUEST_SECONDS: HistogramVec = HistogramVec::new(
    "kubeclaw_gateway_request_seconds",
    "Duration of a workload gateway request in seconds, from the request reaching the router to its response head, by route; a streamed body's duration is not included, so this reflects the response head only.",
    &["route"],
    BUCKETS,
);
static IN_FLIGHT: GaugeVec = GaugeVec::new(
    "kubeclaw_gateway_in_flight",
    "Workload gateway requests currently holding a permit, by pool (pre_auth, llm, mcp, mcp_nested, other, egress, broker_jobs); a request holds pre_auth until it is authenticated and then its route pool, and a streamed response holds the route pool for the stream's lifetime.",
    &["pool"],
);
static TOOL_CALLS: CounterVec = CounterVec::new(
    "kubeclaw_gateway_tool_calls_total",
    "Tool calls made through the gateway /mcp endpoint by callee capability and outcome (ok, callee_error, cancelled when the turn or task ended, client_cancelled when the caller sent notifications/cancelled, capability_unavailable, tool_unknown, tool_unverified, invalid_arguments, deadline when no time was left after the guards, timed_out when the dial did not answer in time, gateway_timeout when the request deadline ended the call, or a refusal's wire code such as outside_run_scope or outside_key_scope); every exit from the check phase on is counted once.",
    &["capability", "outcome"],
);
static TOOL_CALL_SECONDS: HistogramVec = HistogramVec::new(
    "kubeclaw_gateway_tool_call_seconds",
    "Duration of a gateway /mcp tool call in seconds by callee capability, from admission to the result.",
    &["capability"],
    BUCKETS,
);

static LISTINGS: CounterVec = CounterVec::new(
    "kubeclaw_gateway_listing_total",
    "Callee tool listings the gateway resolved through its listing cache (tools/list and the tools/call validation listing; a pinned tool's fresh listing is not counted) by result: hit (served from the cache, no dial), miss (this caller dialled the callee) or failed (the listing failed, timed out or is a remembered failure).",
    &["result"],
);

static FORWARDED: CounterVec = CounterVec::new(
    "kubeclaw_gateway_forwarded_total",
    "Gateway calls this coordinator forwarded to the replica that owns the caller's turn, by result: ok, retried_ok (answered after one re-lookup and retry), owner_changed (the retry found this replica the owner), no_owner (no live owner, answered turn_ended) or unreachable (the owner could not be reached after a re-lookup, answered 503).",
    &["result"],
);
static NOT_OWNER: CounterVec = CounterVec::new(
    "kubeclaw_gateway_not_owner_total",
    "Forwarded gateway calls this coordinator refused with 421 not_owner because it does not own the turn, by reason: not_live (the turn is not live here), fenced (the turn was fenced here) or wrong_instance (the call named another instance).",
    &["reason"],
);

static AUDIT_SUPPRESSED: CounterVec = CounterVec::new(
    "kubeclaw_gateway_audit_suppressed_total",
    "Gateway refusal audit rows not written because the same (code, via, principal, resource) already wrote one inside the 60 s window, by the refusal's code; invalid_token, principal_disabled, token_revoked, wrong_kind, outside_run_scope, outside_key_scope and invalid_workload_token are never suppressed. Codes are a closed set of Reason codes and /mcp tool exit codes.",
    &["reason"],
);

static DELEGATION_REFUSED: CounterVec = CounterVec::new(
    "kubeclaw_gateway_delegation_refused_total",
    "Turn-mode delegation tokens the gateway refused because of the call they were issued for, by reason: call_ended (the call the token was minted for is no longer in flight).",
    &["reason"],
);

static STREAM_CUTS: CounterVec = CounterVec::new(
    "kubeclaw_gateway_stream_cuts_total",
    "LLM proxy streams (messages, chat) the gateway cut after the response started because the caller's turn or task ended, by route and outcome (turn_ended or task_ended). The request counter counts such a stream by its 200 head.",
    &["route", "outcome"],
);

static EGRESS_RATE_LIMITED: CounterVec = CounterVec::new(
    "kubeclaw_egress_events_rate_limited_total",
    "Egress events (counting each event's repeat count) the coordinator dropped at ingest because a per-principal (100 per second, burst 500) or per-source (200 per second, burst 1000, events without a principal) rate limit was spent, by source (broker).",
    &["source"],
);
static EGRESS_EVENTS: CounterVec = CounterVec::new(
    "kubeclaw_egress_events_total",
    "Egress events received on POST /v1/egress-events by result: stored (own row), folded (added to the job's, turn's or unattributed scope's fold row because the scope was over its cap) or invalid (skipped because a field failed validation).",
    &["result"],
);

static EGRESS_DROPPED: CounterVec = CounterVec::new(
    "kubeclaw_egress_events_dropped_total",
    "Egress events the coordinator dropped at ingest instead of storing, by reason: erased (the event's user, or its registered job's user, has been erased, so it is never attributed to them again).",
    &["reason"],
);

static EGRESS_REGISTRATION_FAILURES: kubeclaw_metrics::Counter = kubeclaw_metrics::Counter::new(
    "kubeclaw_egress_workload_registration_failures_total",
    "Tool Jobs and background tasks whose job registry row could not be written; the call fails and no token is minted.",
);

static NESTED_RESULT_NOTICES_DROPPED: kubeclaw_metrics::Counter = kubeclaw_metrics::Counter::new(
    "kubeclaw_gateway_nested_result_notices_dropped_total",
    "Notices on_tool_result guards attached to nested /mcp tool results; a nested result has no user turn to carry one, so each is dropped.",
);

/// Counts `n` dropped notices of the `on_tool_result` guards over one nested `/mcp` result.
pub fn record_nested_result_notice_dropped(n: u64) {
    NESTED_RESULT_NOTICES_DROPPED.add(n);
}

/// Counts one failed egress workload registration.
pub fn registration_failed() {
    EGRESS_REGISTRATION_FAILURES.inc();
}

/// Egress event ingest counters.
pub struct EgressCounts;

impl EgressCounts {
    pub fn rate_limited(source: &str, n: u64) {
        EGRESS_RATE_LIMITED.add(&[source], n);
    }
    pub fn dropped_erased(n: u64) {
        EGRESS_DROPPED.add(&["erased"], n);
    }
    pub fn invalid(n: u64) {
        EGRESS_EVENTS.add(&["invalid"], n);
    }
    pub fn ingested(stored: u64, folded: u64) {
        EGRESS_EVENTS.add(&["stored"], stored);
        EGRESS_EVENTS.add(&["folded"], folded);
    }
}

/// Records one request. `route` is one of `ROUTES`.
pub fn record_request(route: &'static str, outcome: &str, elapsed: Duration) {
    record_request_into(&REQUESTS, &REQUEST_SECONDS, route, outcome, elapsed);
}

fn record_request_into(
    counts: &CounterVec,
    seconds: &HistogramVec,
    route: &str,
    outcome: &str,
    elapsed: Duration,
) {
    counts.inc(&[route, outcome]);
    seconds.observe(&[route], elapsed.as_secs_f64());
}

/// Records one `/mcp tools/call` exit for `capability` (a registry name).
pub fn record_tool_call(capability: &str, outcome: &str, elapsed: Duration) {
    TOOL_CALLS.inc(&[capability, outcome]);
    TOOL_CALL_SECONDS.observe(&[capability], elapsed.as_secs_f64());
}

/// Records one LLM stream cut after its response started; `outcome` is `turn_ended` or `task_ended`.
pub fn record_stream_cut(route: &str, outcome: &str) {
    STREAM_CUTS.inc(&[route, outcome]);
}

/// Counts one forwarded gateway call; `result` is `ok`, `retried_ok`, `owner_changed`, `no_owner` or `unreachable`.
pub fn record_forwarded(result: &'static str) {
    FORWARDED.inc(&[result]);
}

/// Counts one 421 `not_owner`; `reason` is `not_live`, `fenced` or `wrong_instance`.
pub fn record_not_owner(reason: &'static str) {
    NOT_OWNER.inc(&[reason]);
}

/// Counts one turn-mode delegation refused for its call; `reason` is `call_ended`.
pub fn record_delegation_refused(reason: &'static str) {
    DELEGATION_REFUSED.inc(&[reason]);
}

/// Counts one suppressed refusal audit row; `reason` is the refusal's code.
pub fn record_audit_suppressed(reason: &str) {
    AUDIT_SUPPRESSED.inc(&[reason]);
}

/// Records one cached-listing resolution; `result` is `hit`, `miss` or `failed`.
pub fn record_listing(result: &str) {
    LISTINGS.inc(&[result]);
}

/// Entry point of the in-flight gauge.
pub struct InFlight;

impl InFlight {
    /// Raises `kubeclaw_gateway_in_flight{pool}`; the guard lowers it on drop (every exit path).
    pub fn enter(pool: &'static str) -> InFlightGuard {
        Self::enter_into(&IN_FLIGHT, pool)
    }

    fn enter_into(gauge: &'static GaugeVec, pool: &'static str) -> InFlightGuard {
        let handle = gauge.with(&[pool]);
        handle.inc();
        InFlightGuard(handle)
    }
}

#[derive(Debug)]
pub struct InFlightGuard(GaugeHandle);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// Records `client_closed` when dropped armed: the request future was dropped before a response head.
struct ClosedGuard {
    route: &'static str,
    started: std::time::Instant,
    armed: bool,
}

impl Drop for ClosedGuard {
    fn drop(&mut self) {
        if self.armed {
            record_request(self.route, "client_closed", self.started.elapsed());
        }
    }
}

/// The `route` label of a request path, `None` for `/healthz` and unknown paths (not recorded: unbounded paths).
pub fn route_label(path: &str) -> Option<&'static str> {
    Some(match path {
        "/mcp" => "mcp",
        "/v1/messages" => "messages",
        "/v1/chat/completions" => "chat",
        "/v1/embeddings" => "embeddings",
        "/v1/service-token" => "exchange",
        "/v1/agent-runs" => "agent_runs",
        "/v1/egress-events" => "egress_events",
        "/v1/notices" => "notices",
        "/v1/tasks" => "tasks",
        "/v1/exports" => "exports",
        p if p.starts_with("/v1/exports/") => "exports",
        p if p.starts_with("/v1/broker/jobs/") => "broker_jobs",
        p if p.starts_with("/v1/agent-runs/") => "agent_runs",
        p if p.starts_with("/v1/attachments/") => "attachments",
        p if p.starts_with("/v1/tasks/self/") => "task_self",
        p if p.starts_with("/v1/tasks/") => "tasks",
        _ => return None,
    })
}

/// The outcome of a response no handler labelled: `ok` for 2xx, else the `Reason` code of its status.
pub fn outcome_for_status(status: u16) -> &'static str {
    match status {
        200..=299 => "ok",
        401 => "invalid_token",
        403 => "not_permitted",
        404 => "not_found",
        405 => "method_not_allowed",
        413 => "request_too_large",
        429 => "concurrency_cap",
        502 => "upstream_unavailable",
        504 => "gateway_timeout",
        400..=499 => "invalid_request_error",
        _ => "internal_error",
    }
}

/// The `router()` middleware: records one request per routed path.
pub async fn middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(route) = route_label(req.uri().path()) else {
        return next.run(req).await;
    };
    let mut closed = ClosedGuard {
        route,
        started: std::time::Instant::now(),
        armed: true,
    };
    let resp = next.run(req).await;
    closed.armed = false;
    let outcome = resp
        .extensions()
        .get::<GatewayOutcome>()
        .map_or_else(|| outcome_for_status(resp.status().as_u16()), |o| o.0);
    record_request(route, outcome, closed.started.elapsed());
    resp
}

/// Appends the five families.
pub fn render(out: &mut String) {
    // Every pool exists from the start so the gauge is scrapeable at 0.
    for pool in [
        "pre_auth",
        "llm",
        "mcp",
        "mcp_nested",
        "other",
        "egress",
        "broker_jobs",
    ] {
        IN_FLIGHT.with(&[pool]);
    }
    for result in ["hit", "miss", "failed"] {
        LISTINGS.with(&[result]);
    }
    for route in ["messages", "chat"] {
        for outcome in ["turn_ended", "task_ended"] {
            STREAM_CUTS.with(&[route, outcome]);
        }
    }
    EGRESS_RATE_LIMITED.with(&["broker"]);
    EGRESS_DROPPED.with(&["erased"]);
    for result in ["stored", "folded", "invalid"] {
        EGRESS_EVENTS.with(&[result]);
    }
    for result in [
        "ok",
        "retried_ok",
        "owner_changed",
        "no_owner",
        "unreachable",
    ] {
        FORWARDED.with(&[result]);
    }
    for reason in ["not_live", "fenced", "wrong_instance"] {
        NOT_OWNER.with(&[reason]);
    }
    DELEGATION_REFUSED.with(&["call_ended"]);
    REQUESTS.render(out);
    REQUEST_SECONDS.render(out);
    IN_FLIGHT.render(out);
    TOOL_CALLS.render(out);
    TOOL_CALL_SECONDS.render(out);
    LISTINGS.render(out);
    STREAM_CUTS.render(out);
    AUDIT_SUPPRESSED.render(out);
    DELEGATION_REFUSED.render(out);
    EGRESS_RATE_LIMITED.render(out);
    EGRESS_EVENTS.render(out);
    EGRESS_DROPPED.render(out);
    EGRESS_REGISTRATION_FAILURES.render(out);
    NESTED_RESULT_NOTICES_DROPPED.render(out);
    FORWARDED.render(out);
    NOT_OWNER.render(out);
    crate::forward::render(out);
    crate::peer_check::render(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str, series: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
            .map_or(0.0, |v| v.parse().unwrap())
    }

    fn rendered() -> String {
        let mut s = String::new();
        render(&mut s);
        s
    }

    #[test]
    fn render_lists_the_five_families_with_help_and_type() {
        let text = rendered();
        for (name, kind) in [
            ("kubeclaw_gateway_requests_total", "counter"),
            ("kubeclaw_gateway_request_seconds", "histogram"),
            ("kubeclaw_gateway_in_flight", "gauge"),
            ("kubeclaw_gateway_tool_calls_total", "counter"),
            ("kubeclaw_gateway_tool_call_seconds", "histogram"),
            ("kubeclaw_gateway_stream_cuts_total", "counter"),
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "{name}: {text}");
            assert!(
                text.contains(&format!("# TYPE {name} {kind}\n")),
                "{name}: {text}"
            );
        }
        for pool in [
            "pre_auth",
            "llm",
            "mcp",
            "mcp_nested",
            "other",
            "egress",
            "broker_jobs",
        ] {
            assert!(
                text.contains(&format!("kubeclaw_gateway_in_flight{{pool=\"{pool}\"}} ")),
                "{pool}: {text}"
            );
        }
        assert!(
            !text.contains("pool=\"all\""),
            "the C2 pool `all` is retired: {text}"
        );
    }

    #[test]
    fn the_nested_result_notice_counter_renders_at_zero_with_help_and_type() {
        let name = "kubeclaw_gateway_nested_result_notices_dropped_total";
        let text = rendered();
        assert!(text.contains(&format!("# HELP {name} ")), "{text}");
        assert!(text.contains(&format!("# TYPE {name} counter\n")), "{text}");
        // Present from the start (scrapeable at 0 before any drop), unlabelled.
        assert!(
            text.lines().any(|l| l.starts_with(&format!("{name} "))),
            "{text}"
        );
        let before = value(&text, name);
        record_nested_result_notice_dropped(2);
        assert!(value(&rendered(), name) >= before + 2.0);
    }

    #[test]
    fn forwarded_and_not_owner_series_exist_with_help_and_type_lines() {
        let text = rendered();
        for name in [
            "kubeclaw_gateway_forwarded_total",
            "kubeclaw_gateway_not_owner_total",
            "kubeclaw_admin_forwarded_total",
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "{name}: {text}");
            assert!(
                text.contains(&format!("# TYPE {name} counter\n")),
                "{name}: {text}"
            );
        }
        for result in [
            "ok",
            "retried_ok",
            "owner_changed",
            "no_owner",
            "unreachable",
        ] {
            assert!(
                text.contains(&format!(
                    "kubeclaw_gateway_forwarded_total{{result=\"{result}\"}} "
                )),
                "{result}"
            );
        }
        for reason in ["not_live", "fenced", "wrong_instance"] {
            assert!(
                text.contains(&format!(
                    "kubeclaw_gateway_not_owner_total{{reason=\"{reason}\"}} "
                )),
                "{reason}"
            );
        }
    }

    #[test]
    fn request_counter_and_histogram_accumulate_per_route_and_outcome() {
        // Distinct, test-only label values: the statics are process-global.
        static C: CounterVec = CounterVec::new("t_requests_total", "h", &["route", "outcome"]);
        static H: HistogramVec = HistogramVec::new("t_request_seconds", "h", &["route"], BUCKETS);
        record_request_into(&C, &H, "mcp", "ok", Duration::from_millis(30));
        record_request_into(&C, &H, "mcp", "ok", Duration::from_secs(3));
        record_request_into(&C, &H, "mcp", "invalid_token", Duration::from_millis(1));
        record_request_into(&C, &H, "chat", "ok", Duration::from_millis(1));
        let mut t = String::new();
        C.render(&mut t);
        H.render(&mut t);
        assert_eq!(
            value(&t, "t_requests_total{route=\"mcp\",outcome=\"ok\"}"),
            2.0,
            "{t}"
        );
        assert_eq!(
            value(
                &t,
                "t_requests_total{route=\"mcp\",outcome=\"invalid_token\"}"
            ),
            1.0,
            "{t}"
        );
        assert_eq!(
            value(&t, "t_requests_total{route=\"chat\",outcome=\"ok\"}"),
            1.0,
            "{t}"
        );
        assert_eq!(
            value(&t, "t_request_seconds_count{route=\"mcp\"}"),
            3.0,
            "{t}"
        );
        assert_eq!(
            value(&t, "t_request_seconds_bucket{route=\"mcp\",le=\"0.05\"}"),
            2.0,
            "{t}"
        );
        assert_eq!(
            value(&t, "t_request_seconds_count{route=\"chat\"}"),
            1.0,
            "{t}"
        );
    }

    #[test]
    fn tool_call_families_accumulate_per_capability_and_outcome() {
        record_tool_call("zz_test_cap", "callee_error", Duration::from_millis(20));
        record_tool_call("zz_test_cap", "callee_error", Duration::from_millis(20));
        let t = rendered();
        assert_eq!(
            value(&t, "kubeclaw_gateway_tool_calls_total{capability=\"zz_test_cap\",outcome=\"callee_error\"}"),
            2.0,
            "{t}"
        );
        assert_eq!(
            value(
                &t,
                "kubeclaw_gateway_tool_call_seconds_count{capability=\"zz_test_cap\"}"
            ),
            2.0,
            "{t}"
        );
    }

    #[test]
    fn in_flight_gauge_rises_and_falls_with_the_guard() {
        static G: GaugeVec = GaugeVec::new("t_in_flight", "h", &["pool"]);
        let read = || {
            let mut t = String::new();
            G.render(&mut t);
            value(&t, "t_in_flight{pool=\"all\"}")
        };
        let a = InFlight::enter_into(&G, "all");
        let b = InFlight::enter_into(&G, "all");
        assert_eq!(read(), 2.0);
        drop(a);
        assert_eq!(read(), 1.0);
        drop(b);
        assert_eq!(read(), 0.0);
    }

    #[tokio::test]
    async fn a_request_dropped_before_its_head_records_client_closed() {
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::post(std::future::pending::<&'static str>),
            )
            .layer(axum::middleware::from_fn(middleware));
        let read = || {
            value(
                &rendered(),
                "kubeclaw_gateway_requests_total{route=\"mcp\",outcome=\"client_closed\"}",
            )
        };
        let before = read();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(axum::body::Body::empty())
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(50), app.oneshot(req)).await;
        assert!(read() >= before + 1.0);
    }

    #[test]
    fn route_label_is_broker_jobs() {
        let id = "0b9a3c1e-5d2f-4e7a-8c61-9f0d2b3a4c5e";
        assert_eq!(
            route_label(&format!("/v1/broker/jobs/{id}")),
            Some("broker_jobs")
        );
        assert!(ROUTES.contains(&"broker_jobs"));
        assert_eq!(route_label("/v1/broker"), None);
    }

    #[test]
    fn route_label_is_exports() {
        for p in ["/v1/exports", "/v1/exports/x"] {
            assert_eq!(route_label(p), Some("exports"), "{p}");
        }
        assert_eq!(route_label("/v1/exportsX"), None);
        assert!(ROUTES.contains(&"exports"));
    }

    #[test]
    fn route_label_covers_agent_run_subpaths() {
        for p in ["/v1/agent-runs/abc", "/v1/agent-runs/abc/cancel"] {
            assert_eq!(route_label(p), Some("agent_runs"), "{p}");
        }
        assert_eq!(route_label("/v1/agent-runsX"), None);
    }

    #[test]
    fn routes_and_statuses_map_to_the_closed_label_sets() {
        for (p, r) in [
            ("/mcp", "mcp"),
            ("/v1/messages", "messages"),
            ("/v1/chat/completions", "chat"),
            ("/v1/embeddings", "embeddings"),
            ("/v1/attachments/abc", "attachments"),
            ("/v1/service-token", "exchange"),
            ("/v1/tasks/x/complete", "tasks"),
            ("/v1/notices", "notices"),
            ("/v1/tasks", "tasks"),
            ("/v1/tasks/x", "tasks"),
            ("/v1/tasks/x/extend", "tasks"),
            ("/v1/tasks/x/cancel", "tasks"),
            ("/v1/tasks/x/export-token", "tasks"),
            ("/v1/tasks/self/output", "task_self"),
            ("/v1/agent-runs", "agent_runs"),
            ("/v1/broker/jobs/abc", "broker_jobs"),
        ] {
            assert_eq!(route_label(p), Some(r));
            assert!(ROUTES.contains(&r));
        }
        assert_eq!(route_label("/healthz"), None);
        assert_eq!(route_label("/nope"), None);
        assert_eq!(route_label("/v1/taskz"), None);
        assert_eq!(outcome_for_status(204), "ok");
        assert_eq!(outcome_for_status(500), "internal_error");
    }
}

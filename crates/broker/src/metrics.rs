//! Opt-in Prometheus endpoint (docs/specs/2026-11-29-v2-runtime-visibility.md, V8/V10/V11). `KUBECLAW_BROKER_METRICS_BIND`
//! starts a plain-HTTP, unauthenticated listener serving exactly `GET /metrics`; its security basis is the default-deny
//! ingress NetworkPolicy `broker-metrics-ingress`. The broker has no database, so every value is process memory.
//!
//! Families (labels are fixed words or operator-named catalog entry names only; never a user, principal, host, path or
//! token content):
//!
//! * `kubeclaw_broker_requests_total{entry,outcome}`: one per proxied workload request on 8443 (HTTP proxy request,
//!   WebSocket handshake or CONNECT; `/healthz`, `/keys` and `/verify` are not proxied requests). `entry` is the catalog
//!   entry id the request resolved to (`Catalog::route`, or the CONNECT entry picked), `dynamic` for a `/s/<uuid>`
//!   dynamic-service request (the uuid is request-supplied, so it is never a label) or `none` when no entry was resolved.
//! * `kubeclaw_broker_tunnels_active`: CONNECT pipes open now (public, tcp and tunnel entries alike).
//! * `kubeclaw_broker_token_rejections_total{reason}`: one per presented token a verifier refused, on either listener.
//! * `kubeclaw_broker_dns_denied_total`: DNS answers the filtering resolver refused (every address denied or non-IPv4).
//! * `kubeclaw_broker_egress_events_dropped_total{kind}`: denied/failed-attempt events the coordinator reporter dropped because
//!   a queue was full (oldest first); `kind` is `attributed` (the attempt had a workload) or `anonymous`; `rejected` counts events in a batch the
//!   coordinator refused for good (a 4xx other than 408 and 429), which is dropped, not retried. The Envoy data plane's access-log consumer also
//!   counts under `als_slot` (a slot value that failed to decode) and `als_adopt` (a re-adoption its gate refused).
//! * `kubeclaw_broker_scope_refusals_total{reason,layer}`: requests refused by the task target scope or by an entry's request
//!   rules; `reason` is `out_of_scope` or `path_not_allowed`, `layer` is `scope` or `catalog`. All four label sets render from the start.
//! * `kubeclaw_broker_job_token_refused_total{reason}`: Job tokens refused by the job gate; `reason` is `job_ended`, `job_unknown`,
//!   `registry_unavailable`, `peer_mismatch` or `peer_unregistered`.
//! * `kubeclaw_broker_pod_binding_total{mode,outcome}`: pod binding checks of Job tokens; `mode` is `audit` or `enforce` (a token
//!   that is always bound counts under `enforce`), `outcome` is `match`, `mismatch`, `peer_missing` or `unregistered`.
//! * `kubeclaw_broker_legacy_job_token_total`: accepted tokens of the older form that carry no Job id.
//! * `kubeclaw_broker_body_budget_refused_total{reason}`: requests refused because the request-body budget could not be
//!   reserved; `reason` is `token` (the identity's share is held) or `global` (the pool is exhausted).
//!
//! Every label set of the families with fixed labels renders from the start.
//!
//! `outcome` is a closed set decided at ONE point per front door (the wrapper around the handler), from whether an
//! upstream replied and the broker's own status:
//!
//! | outcome           | when |
//! |-------------------|------|
//! | `ok`              | an upstream replied (any status, a 4xx/5xx relayed from it included), or the broker's own 1xx-3xx (CONNECT 200, WebSocket 101) |
//! | `unauthenticated` | broker 401, or 407 (CONNECT without credentials): token missing or invalid |
//! | `denied`          | broker 403: token not authorising the entry, destination or policy refusal, deny-list hit |
//! | `not_found`       | broker 404: no catalog entry for the path |
//! | `upstream_error`  | broker 502 or 504: the dial or the exchange with the upstream failed |
//! | `bad_request`     | any other broker 4xx: malformed request, traversal, body too large, dependency missing |
//! | `error`           | any other broker 5xx: secret store unavailable, concurrency cap, internal failure |
//!
//! `reason` of a token rejection: `expired`, `bad_signature`, `wrong_audience`, `unknown_key`, `wrong_type`,
//! `malformed`, `not_authorized` (verified, but the token does not name the entry), `replayed` (single-use token seen
//! again) and `other`. A request carrying no token at all is not a rejected token; it shows as `unauthenticated`.

use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use kubeclaw_metrics::{Counter, CounterVec, Gauge};

const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// The `entry` label for a request that resolved no catalog entry.
pub const ENTRY_NONE: &str = "none";
/// The `entry` label for a dynamic-service (`/s/<uuid>`) request.
pub const ENTRY_DYNAMIC: &str = "dynamic";

static REQUESTS: CounterVec = CounterVec::new(
    "kubeclaw_broker_requests_total",
    "Proxied workload requests on the broker listener by catalog entry and outcome.",
    &["entry", "outcome"],
);
static TUNNELS_ACTIVE: Gauge = Gauge::new("kubeclaw_broker_tunnels_active", "CONNECT tunnels currently open.");
static TOKEN_REJECTIONS: CounterVec = CounterVec::new(
    "kubeclaw_broker_token_rejections_total",
    "Tokens refused by a broker verifier, by reason.",
    &["reason"],
);
static DNS_DENIED: Counter = Counter::new(
    "kubeclaw_broker_dns_denied_total",
    "DNS answers refused by the broker's filtering resolver.",
);

static EGRESS_EVENTS_DROPPED: CounterVec = CounterVec::new(
    "kubeclaw_broker_egress_events_dropped_total",
    "Egress events the coordinator reporter dropped because its queue was full, by queue kind.",
    &["kind"],
);

static SCOPE_REFUSALS: CounterVec = CounterVec::new(
    "kubeclaw_broker_scope_refusals_total",
    "Requests refused by the task target scope or by an entry's request rules, by reason and layer.",
    &["reason", "layer"],
);

static JOB_TOKEN_REFUSED: CounterVec = CounterVec::new(
    "kubeclaw_broker_job_token_refused_total",
    "Job tokens refused by the job gate, by reason.",
    &["reason"],
);
static POD_BINDING: CounterVec = CounterVec::new(
    "kubeclaw_broker_pod_binding_total",
    "Pod binding checks of Job tokens, by mode and outcome.",
    &["mode", "outcome"],
);
static LEGACY_JOB_TOKEN: Counter = Counter::new(
    "kubeclaw_broker_legacy_job_token_total",
    "Accepted Job tokens of the older form that carry no Job id.",
);

static BODY_BUDGET_REFUSED: CounterVec = CounterVec::new(
    "kubeclaw_broker_body_budget_refused_total",
    "Requests refused because the request-body budget could not be reserved, by reason.",
    &["reason"],
);

/// The closed `reason` set of `kubeclaw_broker_body_budget_refused_total`.
pub const BODY_BUDGET_REASONS: [&str; 2] = ["token", "global"];
/// The closed `reason` set of `kubeclaw_broker_job_token_refused_total`.
pub const JOB_REFUSAL_REASONS: [&str; 5] =
    ["job_ended", "job_unknown", "registry_unavailable", "peer_mismatch", "peer_unregistered"];
/// The closed `mode` set of `kubeclaw_broker_pod_binding_total`.
pub const BINDING_MODES: [&str; 2] = ["audit", "enforce"];
/// The closed `outcome` set of `kubeclaw_broker_pod_binding_total`.
pub const BINDING_OUTCOMES: [&str; 4] = ["match", "mismatch", "peer_missing", "unregistered"];

/// The closed set of `outcome` label values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Unauthenticated,
    Denied,
    NotFound,
    UpstreamError,
    BadRequest,
    Error,
}

impl Outcome {
    pub const ALL: [Outcome; 7] = [
        Outcome::Ok,
        Outcome::Unauthenticated,
        Outcome::Denied,
        Outcome::NotFound,
        Outcome::UpstreamError,
        Outcome::BadRequest,
        Outcome::Error,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Unauthenticated => "unauthenticated",
            Outcome::Denied => "denied",
            Outcome::NotFound => "not_found",
            Outcome::UpstreamError => "upstream_error",
            Outcome::BadRequest => "bad_request",
            Outcome::Error => "error",
        }
    }

    /// The outcome of a finished request: an upstream reply is `ok` whatever its status; otherwise the broker's own
    /// status decides (table in the module doc).
    pub fn classify(status: StatusCode, upstream_replied: bool) -> Outcome {
        if upstream_replied || status.is_success() || status.is_informational() || status.is_redirection() {
            return Outcome::Ok;
        }
        match status.as_u16() {
            401 | 407 => Outcome::Unauthenticated,
            403 => Outcome::Denied,
            404 => Outcome::NotFound,
            502 | 504 => Outcome::UpstreamError,
            400..=499 => Outcome::BadRequest,
            _ => Outcome::Error,
        }
    }
}

/// Response extension set by `relay_upstream_response`: an upstream answered this request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UpstreamReplied;

/// Counts one proxied request. `entry` must be a catalog entry id, [`ENTRY_DYNAMIC`] or [`ENTRY_NONE`].
pub(crate) fn record_request(entry: &str, outcome: Outcome) {
    REQUESTS.inc(&[entry, outcome.as_str()]);
}

/// Counts a finished response of a front door.
pub(crate) fn record_response(entry: &str, resp: &Response) {
    let replied = resp.extensions().get::<UpstreamReplied>().is_some();
    record_request(entry, Outcome::classify(resp.status(), replied));
}

/// Raises `kubeclaw_broker_tunnels_active` while alive; held by the task that owns the open pipe, so every exit path
/// (clean close, idle timeout, upgrade failure, task abort at shutdown) lowers it.
pub(crate) struct TunnelGauge(());

impl TunnelGauge {
    pub(crate) fn open() -> Self {
        TUNNELS_ACTIVE.inc();
        TunnelGauge(())
    }
}

impl Drop for TunnelGauge {
    fn drop(&mut self) {
        TUNNELS_ACTIVE.dec();
    }
}

/// Counts a DNS answer the filtering resolver refused.
pub(crate) fn dns_denied() {
    DNS_DENIED.inc();
}

/// Counts `n` egress events the reporter dropped from the `attributed` or `anonymous` queue.
pub(crate) fn egress_events_dropped(kind: &'static str, n: u64) {
    EGRESS_EVENTS_DROPPED.add(&[kind], n);
}

/// Counts one refusal of the task target scope funnel: `reason` is `out_of_scope` or `path_not_allowed`, `layer` is `scope`
/// or `catalog`.
pub(crate) fn scope_refusal(reason: &'static str, layer: &'static str) {
    SCOPE_REFUSALS.inc(&[reason, layer]);
}

/// Counts one Job token refused by the job gate with one of [`JOB_REFUSAL_REASONS`].
pub(crate) fn job_token_refused(reason: &'static str) {
    JOB_TOKEN_REFUSED.inc(&[reason]);
}

/// Counts one pod binding check: `mode` is one of [`BINDING_MODES`], `outcome` one of [`BINDING_OUTCOMES`].
pub(crate) fn pod_binding(mode: &'static str, outcome: &'static str) {
    POD_BINDING.inc(&[mode, outcome]);
}

/// Counts one request refused by the body budget: `reason` is `token` (the identity's share) or `global`.
#[allow(dead_code)] // consumed by the proxy handler
pub(crate) fn body_budget_refused(reason: &'static str) {
    BODY_BUDGET_REFUSED.inc(&[reason]);
}

/// Counts an accepted Job token that carries no Job id.
pub(crate) fn legacy_job_token() {
    LEGACY_JOB_TOKEN.inc();
}

/// Counts a token refused with a fixed reason word.
pub(crate) fn token_rejected_with(reason: &'static str) {
    TOKEN_REJECTIONS.inc(&[reason]);
}

/// Counts a token a verifier refused with `err`.
pub(crate) fn token_rejected(err: &anyhow::Error) {
    token_rejected_with(rejection_reason(err));
}

/// The closed `reason` word for a verifier error: the `jsonwebtoken` error kind when there is one, else the verifiers' own
/// fixed message prefixes (pinned by the tests), else `other`.
pub fn rejection_reason(err: &anyhow::Error) -> &'static str {
    use jsonwebtoken::errors::ErrorKind;
    use kubeclaw_capability_sdk::VerifyError;
    // The SDK's typed error (what `decoding_key` returns, so the kid and header failures of every verifier).
    if let Some(e) = err.downcast_ref::<VerifyError>() {
        return match e {
            VerifyError::Expired(_) => "expired",
            VerifyError::Signature(_) => "bad_signature",
            VerifyError::WrongAudience(_) => "wrong_audience",
            VerifyError::UnknownKid(_) => "unknown_key",
            VerifyError::WrongType(_) => "wrong_type",
            VerifyError::Malformed(_) | VerifyError::MissingKid | VerifyError::WrongAlgorithm(_) => {
                "malformed"
            }
            _ => "other",
        };
    }
    if let Some(e) = err.downcast_ref::<jsonwebtoken::errors::Error>() {
        return match e.kind() {
            ErrorKind::ExpiredSignature => "expired",
            ErrorKind::InvalidSignature => "bad_signature",
            ErrorKind::InvalidAudience => "wrong_audience",
            ErrorKind::InvalidToken
            | ErrorKind::Base64(_)
            | ErrorKind::Json(_)
            | ErrorKind::Utf8(_)
            | ErrorKind::MissingRequiredClaim(_)
            | ErrorKind::InvalidAlgorithm
            | ErrorKind::InvalidAlgorithmName => "malformed",
            _ => "other",
        };
    }
    let msg = err.to_string();
    if msg.starts_with("unknown signing key id") {
        "unknown_key"
    } else if msg.starts_with("token has no kid") {
        "malformed"
    } else if msg.starts_with("token typ ") {
        "wrong_type"
    } else if msg.contains("has expired") {
        "expired"
    } else if msg.starts_with("secret-admin token")
        || msg.starts_with("broker token")
        || msg.starts_with("a broker token must")
        || msg.starts_with("a broker-job token must")
        || msg.starts_with("a broker-scoped token must")
        || msg.starts_with("a tunnel token must")
        || msg.starts_with("token job id")
    {
        "malformed"
    } else {
        "other"
    }
}

/// The closed `reason` set, for the tests.
pub const REJECTION_REASONS: [&str; 9] = [
    "expired",
    "bad_signature",
    "wrong_audience",
    "unknown_key",
    "wrong_type",
    "malformed",
    "not_authorized",
    "replayed",
    "other",
];

/// Parses `KUBECLAW_BROKER_METRICS_BIND`: unset or empty is no listener, anything else must be a socket address.
pub fn parse_bind(raw: Option<&str>) -> anyhow::Result<Option<std::net::SocketAddr>> {
    match raw {
        None | Some("") => Ok(None),
        Some(v) => v
            .parse()
            .map(Some)
            .map_err(|e| anyhow::anyhow!("KUBECLAW_BROKER_METRICS_BIND must be a socket address: {e}")),
    }
}

/// All families.
pub fn render_all() -> String {
    let mut out = String::new();
    REQUESTS.render(&mut out);
    TUNNELS_ACTIVE.render(&mut out);
    TOKEN_REJECTIONS.render(&mut out);
    DNS_DENIED.render(&mut out);
    EGRESS_EVENTS_DROPPED.render(&mut out);
    // Every label set exists from the start, so a rate query has a zero to start from.
    for reason in ["out_of_scope", "path_not_allowed"] {
        for layer in ["scope", "catalog"] {
            let _ = SCOPE_REFUSALS.with(&[reason, layer]);
        }
    }
    SCOPE_REFUSALS.render(&mut out);
    for reason in JOB_REFUSAL_REASONS {
        let _ = JOB_TOKEN_REFUSED.with(&[reason]);
    }
    JOB_TOKEN_REFUSED.render(&mut out);
    for mode in BINDING_MODES {
        for outcome in BINDING_OUTCOMES {
            let _ = POD_BINDING.with(&[mode, outcome]);
        }
    }
    POD_BINDING.render(&mut out);
    LEGACY_JOB_TOKEN.render(&mut out);
    for reason in BODY_BUDGET_REASONS {
        let _ = BODY_BUDGET_REFUSED.with(&[reason]);
    }
    BODY_BUDGET_REFUSED.render(&mut out);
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
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn render_contains_all_families_with_help_and_type_once() {
        let text = render_all();
        for (name, kind) in [
            ("kubeclaw_broker_requests_total", "counter"),
            ("kubeclaw_broker_tunnels_active", "gauge"),
            ("kubeclaw_broker_token_rejections_total", "counter"),
            ("kubeclaw_broker_dns_denied_total", "counter"),
            ("kubeclaw_broker_egress_events_dropped_total", "counter"),
            ("kubeclaw_broker_scope_refusals_total", "counter"),
            ("kubeclaw_broker_job_token_refused_total", "counter"),
            ("kubeclaw_broker_pod_binding_total", "counter"),
            ("kubeclaw_broker_legacy_job_token_total", "counter"),
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "{name}: {text}");
            assert!(text.contains(&format!("# TYPE {name} {kind}\n")), "{name}: {text}");
        }
        let mut typed: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("# TYPE ")).filter_map(|l| l.split(' ').next()).collect();
        let n = typed.len();
        typed.sort_unstable();
        typed.dedup();
        assert_eq!(typed.len(), n, "a family is rendered twice: {text}");
    }

    #[test]
    fn scope_refusals_family_renders_all_four_label_sets() {
        let text = render_all();
        assert!(text.contains("# TYPE kubeclaw_broker_scope_refusals_total counter\n"), "{text}");
        for reason in ["out_of_scope", "path_not_allowed"] {
            for layer in ["scope", "catalog"] {
                let series = format!("kubeclaw_broker_scope_refusals_total{{reason=\"{reason}\",layer=\"{layer}\"}} ");
                assert!(text.contains(&series), "{series}: {text}");
            }
        }
    }

    #[test]
    fn metrics_label_sets_are_closed() {
        assert_eq!(
            JOB_REFUSAL_REASONS.to_vec(),
            crate::egress_report::Reason::ALL[15..].iter().map(|r| r.as_str()).collect::<Vec<_>>()
        );
        let text = render_all();
        for reason in JOB_REFUSAL_REASONS {
            let series = format!("kubeclaw_broker_job_token_refused_total{{reason=\"{reason}\"}} ");
            assert!(text.contains(&series), "{series}: {text}");
        }
        for mode in BINDING_MODES {
            for outcome in BINDING_OUTCOMES {
                let series = format!("kubeclaw_broker_pod_binding_total{{mode=\"{mode}\",outcome=\"{outcome}\"}} ");
                assert!(text.contains(&series), "{series}: {text}");
            }
        }
        assert!(text.contains("kubeclaw_broker_legacy_job_token_total 0\n") || text.contains("kubeclaw_broker_legacy_job_token_total "), "{text}");
        let count = |prefix: &str| text.lines().filter(|l| l.starts_with(prefix)).count();
        assert_eq!(count("kubeclaw_broker_job_token_refused_total{"), 5, "{text}");
        assert_eq!(count("kubeclaw_broker_pod_binding_total{"), 8, "{text}");
    }

    #[test]
    fn job_gate_counters_count_by_delta() {
        let read = |prefix: &str| {
            render_all()
                .lines()
                .find_map(|l| l.strip_prefix(prefix))
                .map(|v| v.parse::<u64>().unwrap())
                .unwrap()
        };
        let a = "kubeclaw_broker_job_token_refused_total{reason=\"job_ended\"} ";
        let b = "kubeclaw_broker_pod_binding_total{mode=\"audit\",outcome=\"match\"} ";
        let c = "kubeclaw_broker_legacy_job_token_total ";
        let (ra, rb, rc) = (read(a), read(b), read(c));
        job_token_refused("job_ended");
        pod_binding("audit", "match");
        legacy_job_token();
        assert!(read(a) > ra && read(b) > rb && read(c) > rc);
    }

    #[test]
    fn scope_refusal_counts_by_delta() {
        let read = || {
            render_all()
                .lines()
                .find_map(|l| l.strip_prefix("kubeclaw_broker_scope_refusals_total{reason=\"out_of_scope\",layer=\"catalog\"} "))
                .map(|v| v.parse::<u64>().unwrap())
                .unwrap()
        };
        let before = read();
        scope_refusal("out_of_scope", "catalog");
        scope_refusal("out_of_scope", "catalog");
        assert_eq!(read() - before, 2);
    }

    #[test]
    fn body_budget_series_exist_at_zero_and_count() {
        let text = render_all();
        assert!(text.contains("# TYPE kubeclaw_broker_body_budget_refused_total counter\n"), "{text}");
        for reason in BODY_BUDGET_REASONS {
            let series = format!("kubeclaw_broker_body_budget_refused_total{{reason=\"{reason}\"}} ");
            assert!(text.contains(&series), "{series}: {text}");
        }
        let read = || {
            render_all()
                .lines()
                .find_map(|l| l.strip_prefix("kubeclaw_broker_body_budget_refused_total{reason=\"global\"} "))
                .map(|v| v.parse::<u64>().unwrap())
                .unwrap()
        };
        let before = read();
        body_budget_refused("global");
        assert!(read() > before);
    }

    #[test]
    fn bind_parses_like_the_coordinators() {
        assert_eq!(parse_bind(None).unwrap(), None);
        assert_eq!(parse_bind(Some("")).unwrap(), None);
        assert_eq!(parse_bind(Some("0.0.0.0:9005")).unwrap(), Some("0.0.0.0:9005".parse().unwrap()));
        let e = parse_bind(Some("nonsense")).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_BROKER_METRICS_BIND"), "{e}");
    }

    #[test]
    fn outcome_words_are_fixed_and_distinct() {
        let words: Vec<&str> = Outcome::ALL.iter().map(|o| o.as_str()).collect();
        assert_eq!(words, ["ok", "unauthenticated", "denied", "not_found", "upstream_error", "bad_request", "error"]);
    }

    #[test]
    fn classify_follows_the_documented_table() {
        let c = |s: u16, r: bool| Outcome::classify(StatusCode::from_u16(s).unwrap(), r);
        assert_eq!(c(200, false), Outcome::Ok);
        assert_eq!(c(101, false), Outcome::Ok);
        assert_eq!(c(500, true), Outcome::Ok, "an upstream 5xx is still an upstream reply");
        assert_eq!(c(401, true), Outcome::Ok);
        assert_eq!(c(401, false), Outcome::Unauthenticated);
        assert_eq!(c(407, false), Outcome::Unauthenticated);
        assert_eq!(c(403, false), Outcome::Denied);
        assert_eq!(c(404, false), Outcome::NotFound);
        assert_eq!(c(502, false), Outcome::UpstreamError);
        assert_eq!(c(504, false), Outcome::UpstreamError);
        assert_eq!(c(400, false), Outcome::BadRequest);
        assert_eq!(c(413, false), Outcome::BadRequest);
        assert_eq!(c(500, false), Outcome::Error);
        assert_eq!(c(503, false), Outcome::Error);
    }

    #[test]
    fn rejection_reasons_come_from_the_closed_set() {
        use crate::token::KeyRing;
        use std::time::Duration;
        let ring = KeyRing::generate("k1");
        let other = KeyRing::generate("k1");
        let tok = ring.mint("w", "s", &[], Duration::from_secs(60), &crate::ScopeClaim::Unscoped).unwrap();
        assert_eq!(rejection_reason(&other.verify(&tok).unwrap_err()), "bad_signature");
        assert_eq!(rejection_reason(&ring.verify("not-a-jwt").unwrap_err()), "malformed");
        let unknown = KeyRing::generate("k2").mint("w", "s", &[], Duration::from_secs(60), &crate::ScopeClaim::Unscoped).unwrap();
        assert_eq!(rejection_reason(&ring.verify(&unknown).unwrap_err()), "unknown_key");
        assert_eq!(rejection_reason(&ring.verify_tunnel(&tok).unwrap_err()), "wrong_type");
        let expired = ring.mint("w", "s", &[], Duration::ZERO, &crate::ScopeClaim::Unscoped).unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(rejection_reason(&ring.verify(&expired).unwrap_err()), "expired");
        assert_eq!(rejection_reason(&anyhow::anyhow!("something else")), "other");
        // The job-id shape refusals of a verified token are typed, not `other`.
        for msg in [
            "a broker token must not carry a job id",
            "a broker-job token must not carry a target scope",
            "token job id 'X' is not a canonical uuid",
            "token job id differs from its workload",
            "a tunnel token must not carry a job id",
        ] {
            assert_eq!(rejection_reason(&anyhow::anyhow!(msg)), "malformed", "{msg}");
        }
        for r in ["expired", "bad_signature", "wrong_audience", "unknown_key", "wrong_type", "malformed", "other"] {
            assert!(REJECTION_REASONS.contains(&r));
        }
    }

    async fn call(method: &str, path: &str) -> Response {
        router().oneshot(Request::builder().method(method).uri(path).body(Body::empty()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn get_metrics_is_200_with_the_exposition_headers() {
        let r = call("GET", "/metrics").await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-type"], CONTENT_TYPE);
        assert_eq!(r.headers()["cache-control"], "no-store");
    }

    #[tokio::test]
    async fn other_methods_are_405_with_allow_and_other_paths_are_404() {
        for m in ["POST", "HEAD", "PUT", "DELETE"] {
            let r = call(m, "/metrics").await;
            assert_eq!(r.status(), 405, "{m}");
            assert_eq!(r.headers()["allow"], "GET", "{m}");
        }
        for p in ["/healthz", "/", "/metrics/x", "/nope"] {
            assert_eq!(call("GET", p).await.status(), 404, "{p}");
        }
    }
}

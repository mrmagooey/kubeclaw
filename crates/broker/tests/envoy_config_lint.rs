//! N3 Task 8: static lint of `crates/broker/envoy/envoy.yaml` against spec 5.5 and section 7.
//!
//! Everything but the last test runs without docker (the YAML is parsed with `serde_yaml`).
//! The last test (`#[ignore]`) runs `envoy --mode validate` in the pinned image.

use kubeclaw_broker::decision::timeouts::{
    NON_PUBLIC_CONNECT, PIPE_IDLE, PUBLIC_CONNECT, PUBLIC_READ_GAP,
};
use kubeclaw_broker::envoy::testkit::{render, validate_config, Overrides, ENVOY_YAML};
use serde_yaml::Value;

fn doc() -> Value {
    serde_yaml::from_str(ENVOY_YAML).expect("envoy.yaml parses")
}

fn at<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&Value::Null)
}

fn path<'a>(v: &'a Value, p: &str) -> &'a Value {
    p.split('.').fold(v, |acc, k| match k.parse::<usize>() {
        Ok(i) => acc.get(i).unwrap_or(&Value::Null),
        Err(_) => at(acc, k),
    })
}

fn seq(v: &Value) -> &[Value] {
    v.as_sequence().map(|s| s.as_slice()).unwrap_or(&[])
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// Visits every mapping key/value pair at any depth.
fn walk(v: &Value, f: &mut dyn FnMut(&str, &Value)) {
    match v {
        Value::Mapping(m) => {
            for (k, val) in m {
                f(k.as_str().unwrap_or(""), val);
                walk(val, f);
            }
        }
        Value::Sequence(q) => q.iter().for_each(|x| walk(x, f)),
        _ => {}
    }
}

fn listener<'a>(d: &'a Value, name: &str) -> &'a Value {
    seq(path(d, "static_resources.listeners"))
        .iter()
        .find(|l| s(at(l, "name")) == name)
        .unwrap_or_else(|| panic!("listener {name}"))
}

fn hcm(l: &Value) -> &Value {
    path(l, "filter_chains.0.filters.0.typed_config")
}

fn routes(d: &Value) -> &[Value] {
    seq(path(
        hcm(listener(d, "http")),
        "route_config.virtual_hosts.0.routes",
    ))
}

/// Every route of every virtual host of every HCM of every filter chain of every listener.
fn all_routes(d: &Value) -> Vec<&Value> {
    let mut out = vec![];
    for l in seq(path(d, "static_resources.listeners")) {
        for fc in seq(at(l, "filter_chains")) {
            for f in seq(at(fc, "filters")) {
                for vh in seq(path(f, "typed_config.route_config.virtual_hosts")) {
                    out.extend(seq(at(vh, "routes")));
                }
            }
        }
    }
    out
}

fn clusters(d: &Value) -> &[Value] {
    seq(path(d, "static_resources.clusters"))
}

fn cluster<'a>(d: &'a Value, name: &str) -> &'a Value {
    clusters(d)
        .iter()
        .find(|c| s(at(c, "name")) == name)
        .unwrap_or_else(|| panic!("cluster {name}"))
}

fn http_filter<'a>(d: &'a Value, name: &str) -> &'a Value {
    seq(at(hcm(listener(d, "http")), "http_filters"))
        .iter()
        .find(|f| s(at(f, "name")) == name)
        .unwrap_or_else(|| panic!("http filter {name}"))
}

fn dur(v: &Value) -> u64 {
    s(v).trim_end_matches('s').parse().expect("seconds value")
}

const AUTHZ: &str = "envoy.filters.http.ext_authz";
const BUFFER: &str = "envoy.filters.http.buffer";

#[test]
fn only_original_dst_and_static_clusters_and_no_dns() {
    let d = doc();
    for c in clusters(&d) {
        let t = s(at(c, "type"));
        assert!(t == "ORIGINAL_DST" || t == "STATIC", "cluster type {t}");
    }
    walk(&d, &mut |k, _| {
        assert!(!k.starts_with("dns_"), "dns field {k}");
        assert!(!k.contains("dns_resolver"), "dns field {k}");
    });
    assert!(!ENVOY_YAML.contains("LOGICAL_DNS") && !ENVOY_YAML.contains("STRICT_DNS"));
}

#[test]
fn no_file_or_stdio_access_logger_and_header_logging_is_the_slot_only() {
    let d = doc();
    walk(&d, &mut |k, v| {
        if k == "name" {
            let n = s(v);
            for bad in ["file_access_log", "stdout_access_log", "stderr_access_log"] {
                assert!(!n.contains(bad), "logger {n}");
            }
            assert!(n != "envoy.access_loggers.file");
            assert!(n != "envoy.access_loggers.stream");
            assert!(!n.starts_with("envoy.access_loggers.std"));
        }
        assert!(k != "path" || !s(v).ends_with(".log"), "log file path");
    });
    let mut loggers = 0;
    let mut slot_key_visits = 0;
    walk(&d, &mut |k, v| {
        if k == "access_log" {
            for l in seq(v) {
                loggers += 1;
                assert_eq!(s(at(l, "name")), "envoy.access_loggers.http_grpc");
            }
        }
        if k.starts_with("additional_") && k.ends_with("_headers_to_log") {
            let names: Vec<&str> = seq(v).iter().map(s).collect();
            if k == "additional_request_headers_to_log" {
                slot_key_visits += 1;
                assert_eq!(names, ["x-kubeclaw-slot"]);
            } else {
                assert!(names.is_empty(), "{k} must be empty");
            }
        }
        if k.ends_with("headers_to_log") {
            for n in seq(v).iter().map(s) {
                let l = n.to_ascii_lowercase();
                assert!(
                    !l.contains("authorization") && !l.contains("token"),
                    "{k}: {n}"
                );
            }
        }
    });
    assert_eq!(
        slot_key_visits, 1,
        "additional_request_headers_to_log present exactly once"
    );
    assert_eq!(loggers, 1, "exactly the one http_grpc ALS logger");
}

#[test]
fn cluster_header_routes_are_authz_governed_and_disabled_routes_are_fixed() {
    let d = doc();
    let mut header_routes = 0;
    let mut disabled_routes = 0;
    let all = all_routes(&d);
    assert!(all.len() >= 10, "visited only {} routes", all.len());
    for r in all {
        let disabled = path(r, "typed_per_filter_config")
            .get(AUTHZ)
            .map(|c| at(c, "disabled") == &Value::Bool(true))
            .unwrap_or(false);
        let route = at(r, "route");
        let by_header = route.get("cluster_header").is_some();
        if by_header {
            header_routes += 1;
            assert!(!disabled, "cluster_header route without authz: {r:?}");
        }
        if disabled {
            disabled_routes += 1;
            assert!(!by_header);
            assert!(
                route.get("cluster").is_some_and(|c| c.is_string()),
                "authz-disabled route must name a fixed cluster"
            );
            assert_eq!(s(at(r, "name")), "control", "ALS excludes route `control`");
            assert_eq!(s(at(route, "cluster")), "broker_router");
        }
    }
    assert!(header_routes >= 1, "no cluster_header route visited");
    assert_eq!(disabled_routes, 4, "control routes visited");
}

#[test]
fn hcm_rules_of_spec_5_5() {
    let d = doc();
    let h = hcm(listener(&d, "http"));
    assert_eq!(at(h, "normalize_path"), &Value::Bool(false));
    assert_eq!(at(h, "merge_slashes"), &Value::Bool(false));
    assert_eq!(
        s(at(h, "path_with_escaped_slashes_action")),
        "KEEP_UNCHANGED"
    );
    assert_eq!(at(h, "skip_xff_append"), &Value::Bool(true));
    assert_eq!(at(h, "use_remote_address"), &Value::Bool(false));
    assert_eq!(at(h, "generate_request_id"), &Value::Bool(false));
    assert_eq!(at(h, "preserve_external_request_id"), &Value::Bool(true));
    assert_eq!(at(h, "max_request_headers_kb").as_u64(), Some(496));
    assert_eq!(496 * 1024, 507_904);
    assert_eq!(dur(at(h, "stream_idle_timeout")), 300);
    assert_eq!(dur(at(h, "request_headers_timeout")), 10);
    // A connection with no active stream is closed at 60 s; tunnels and streamed responses are active streams.
    assert_eq!(
        dur(path(h, "common_http_protocol_options.idle_timeout")),
        60
    );
    walk(&d, &mut |k, _| {
        assert_ne!(
            k, "request_timeout",
            "no HCM request_timeout: it would cut a long body or response"
        )
    });
    assert_eq!(s(at(h, "codec_type")), "HTTP1");
    let router = http_filter(&d, "envoy.filters.http.router");
    assert_eq!(
        path(router, "typed_config.suppress_envoy_headers"),
        &Value::Bool(true)
    );
    assert_eq!(
        dur(path(h, "access_log_options.access_log_flush_interval")),
        2
    );
}

#[test]
fn ext_authz_rules_of_spec_5_5() {
    let d = doc();
    let c = at(http_filter(&d, AUTHZ), "typed_config");
    assert_eq!(dur(path(c, "grpc_service.timeout")), 2);
    assert_eq!(at(c, "failure_mode_allow"), &Value::Bool(false));
    assert_eq!(s(path(c, "status_on_error.code")), "ServiceUnavailable");
    assert_eq!(at(c, "clear_route_cache"), &Value::Bool(true));
    assert!(
        c.get("with_request_body").is_none(),
        "no request body to authz"
    );
    assert_eq!(path(c, "grpc_service.envoy_grpc.cluster_name"), "authz");
}

#[test]
fn strip_first_filter_precedes_authz() {
    let d = doc();
    let names: Vec<&str> = seq(at(hcm(listener(&d, "http")), "http_filters"))
        .iter()
        .map(|f| s(at(f, "name")))
        .collect();
    assert_eq!(
        names,
        [
            "envoy.filters.http.lua",
            AUTHZ,
            BUFFER,
            "envoy.filters.http.router"
        ]
    );
}

/// N3 Task 10: the response side the conformance suite needs. The first local-reply mapper leaves the decision's own
/// refusals (flag UAEX) untouched, every later one carries an empty or fixed body, the access log is not batched, and
/// the Lua filter owns the 101 header allow-list and never strips an upstream's content-length.
#[test]
fn response_side_follows_task_10() {
    let d = doc();
    let h = hcm(listener(&d, "http"));
    let mappers = seq(path(h, "local_reply_config.mappers"));
    let first = &mappers[0];
    assert_eq!(
        path(first, "filter.response_flag_filter.flags.0"),
        &Value::String("UAEX".into())
    );
    assert!(
        first.get("status_code").is_none() && first.get("body").is_none(),
        "{first:?}"
    );
    assert!(
        mappers[1..].iter().all(|m| m.get("body").is_some()),
        "a mapper after the pass-through has no body"
    );
    // The overload answer is the last mapper and matches by status (the HCM's shed reply carries no OM flag), so
    // the upstream-failure flags must be answered 502 before it.
    let pos = |needle: &str| {
        mappers
            .iter()
            .position(|m| format!("{m:?}").contains(needle))
            .unwrap_or_else(|| panic!("no mapper with {needle}"))
    };
    let (reset, overload) = (pos("\"URX\""), pos("overloaded"));
    assert!(
        reset < overload,
        "the upstream-reset mapper must precede the overload one"
    );
    assert_eq!(
        overload,
        mappers.len() - 1,
        "the overload mapper is the last"
    );
    assert_eq!(
        path(&mappers[reset], "status_code").as_u64(),
        Some(502),
        "upstream reset answers 502"
    );
    let log = &seq(at(h, "access_log"))[0];
    assert_eq!(
        path(log, "typed_config.common_config.buffer_size_bytes").as_u64(),
        Some(0)
    );
    let lua = s(path(
        http_filter(&d, "envoy.filters.http.lua"),
        "typed_config.default_source_code.inline_string",
    ));
    for needle in [
        "function envoy_on_response",
        "sec-websocket-accept",
        "sec-websocket-extensions",
        "upstream request failed",
    ] {
        assert!(lua.contains(needle), "the Lua filter lost {needle}");
    }
    assert!(
        !lua.contains("remove(\"content-length\")"),
        "the upstream's content-length is relayed, never stripped"
    );
}

#[test]
fn buffer_cap_is_8_mib_and_disabled_exactly_on_connect_and_ws() {
    let d = doc();
    let b = http_filter(&d, BUFFER);
    assert_eq!(
        path(b, "typed_config.max_request_bytes").as_u64(),
        Some(8_388_608)
    );
    let mut off: Vec<String> = vec![];
    for r in routes(&d) {
        let cfg = path(r, "typed_per_filter_config");
        if let Some(bp) = cfg.get(BUFFER) {
            assert_eq!(at(bp, "disabled"), &Value::Bool(true));
            let m = at(r, "match");
            off.push(if m.get("connect_matcher").is_some() {
                "connect".into()
            } else if seq(at(m, "headers"))
                .iter()
                .any(|h| s(at(h, "name")) == "upgrade")
            {
                "websocket".into()
            } else {
                format!("other {r:?}")
            });
        }
    }
    assert_eq!(off, ["connect", "websocket"]);
}

#[test]
fn route_timeouts_follow_decision_5() {
    let d = doc();
    let rs = routes(&d);
    let find = |pred: &dyn Fn(&Value) -> bool| rs.iter().find(|r| pred(at(r, "match"))).unwrap();
    let connect = find(&|m| m.get("connect_matcher").is_some());
    assert_eq!(
        dur(path(connect, "route.idle_timeout")),
        PIPE_IDLE.as_secs()
    );
    let ws = find(&|m| {
        seq(at(m, "headers"))
            .iter()
            .any(|h| s(at(h, "name")) == "upgrade")
    });
    assert_eq!(dur(path(ws, "route.idle_timeout")), PIPE_IDLE.as_secs());
    assert_eq!(dur(path(ws, "route.timeout")), 0);
    let public = find(&|m| {
        seq(at(m, "headers"))
            .iter()
            .any(|h| s(path(h, "string_match.safe_regex.regex")).contains("_public"))
    });
    assert_eq!(
        dur(path(public, "route.idle_timeout")),
        PUBLIC_READ_GAP.as_secs()
    );
    let last = rs.last().unwrap();
    assert_eq!(dur(path(last, "route.idle_timeout")), 0);
    assert_eq!(dur(path(last, "route.timeout")), 0);
}

/// The shipped Envoy file exists in three places that must not drift, and each carries the header timeout.
#[test]
fn the_three_envoy_copies_are_byte_equal_and_carry_the_header_timeout() {
    let crate_copy = include_str!("../envoy/envoy.yaml");
    let kustomize_copy = include_str!("../../../deploy/components/envoy-egress/envoy.yaml");
    let chart_copy = include_str!("../../../charts/kubeclaw/files/envoy.yaml");
    assert_eq!(crate_copy, kustomize_copy, "kustomize copy drifted");
    assert_eq!(crate_copy, chart_copy, "chart copy drifted");
    assert!(
        crate_copy
            .lines()
            .any(|l| l.trim_start().starts_with("request_headers_timeout: 10s")),
        "the data listener sets request_headers_timeout: 10s"
    );
    assert!(
        crate_copy
            .lines()
            .any(|l| l.trim_start().starts_with("idle_timeout: 60s")),
        "the data listener sets common_http_protocol_options.idle_timeout: 60s"
    );
}

/// Task 10 fix 1 and 2: only a handshake-shaped request (route 3b, before ext_authz) may upgrade; the last route refuses
/// every other websocket upgrade; HTTP/1.0 is accepted with a default host.
#[test]
fn only_handshake_shaped_requests_may_upgrade_and_http_10_is_served() {
    let d = doc();
    let rs = routes(&d);
    let last = rs.last().unwrap();
    assert_eq!(
        path(last, "route.upgrade_configs.0.upgrade_type"),
        &Value::String("websocket".into())
    );
    assert_eq!(
        path(last, "route.upgrade_configs.0.enabled"),
        &Value::Bool(false)
    );
    let shaped = |r: &&Value| {
        let names: Vec<&str> = seq(path(r, "match.headers"))
            .iter()
            .map(|h| s(at(h, "name")))
            .collect();
        [
            "upgrade",
            "sec-websocket-version",
            "sec-websocket-key",
            "connection",
            ":method",
        ]
        .iter()
        .all(|n| names.contains(n))
    };
    // Route 3 (static cluster) carries the whole handshake shape; route 3b (no cluster yet) is the only other route
    // that matches an upgrade.
    assert_eq!(rs.iter().filter(shaped).count(), 1);
    assert_eq!(
        rs.iter()
            .filter(|r| seq(path(r, "match.headers"))
                .iter()
                .any(|h| s(at(h, "name")) == "upgrade"))
            .count(),
        2
    );
    let h = hcm(listener(&d, "http"));
    assert_eq!(
        path(h, "http_protocol_options.accept_http_10"),
        &Value::Bool(true)
    );
    assert!(path(h, "http_protocol_options.default_host_for_http_10")
        .as_str()
        .is_some());
}

#[test]
fn cluster_matrix() {
    let d = doc();
    let upstream_names = [
        "envoy.filters.http.header_mutation",
        "envoy.filters.http.upstream_codec",
    ];
    let matrix: [(&str, u64, bool, bool); 6] = [
        // name, connect_timeout secs, http (has explicit http/1 options), tls
        ("plain", NON_PUBLIC_CONNECT.as_secs(), true, false),
        ("plain_public", PUBLIC_CONNECT.as_secs(), true, false),
        ("tls", NON_PUBLIC_CONNECT.as_secs(), true, true),
        ("tls_public", PUBLIC_CONNECT.as_secs(), true, true),
        ("tcp", NON_PUBLIC_CONNECT.as_secs(), false, false),
        ("tcp_public", PUBLIC_CONNECT.as_secs(), false, false),
    ];
    for (name, secs, http, tls) in matrix {
        let c = cluster(&d, name);
        assert_eq!(s(at(c, "type")), "ORIGINAL_DST", "{name}");
        assert_eq!(s(at(c, "lb_policy")), "CLUSTER_PROVIDED", "{name}");
        assert_eq!(
            dur(at(c, "connect_timeout")),
            secs,
            "{name} connect_timeout"
        );
        assert_eq!(
            path(c, "original_dst_lb_config.use_http_header"),
            &Value::Bool(true)
        );
        let opts = at(
            at(c, "typed_extension_protocol_options"),
            "envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
        );
        if http {
            let e = at(opts, "explicit_http_config");
            assert!(
                e.get("http_protocol_options").is_some(),
                "{name}: HTTP/1 only"
            );
            assert!(e.get("http2_protocol_options").is_none(), "{name}");
            let f: Vec<&str> = seq(at(opts, "http_filters"))
                .iter()
                .map(|f| s(at(f, "name")))
                .collect();
            assert_eq!(f, upstream_names, "{name} upstream filters");
        } else {
            assert!(
                opts.is_null(),
                "{name}: raw tunnel cluster has no HTTP options"
            );
        }
        assert_eq!(c.get("transport_socket").is_some(), tls, "{name} tls");
    }
    for c in clusters(&d) {
        let n = s(at(c, "name"));
        assert!(
            path(c, "circuit_breakers.thresholds.0.max_connections").is_u64(),
            "{n}: max_connections"
        );
    }
    assert_eq!(dur(at(cluster(&d, "authz"), "connect_timeout")), 1);
}

#[test]
fn no_virtual_host_carries_per_filter_config_and_ext_authz_has_no_filter_enabled() {
    let d = doc();
    let mut vhosts = 0;
    for l in seq(path(&d, "static_resources.listeners")) {
        for fc in seq(at(l, "filter_chains")) {
            for f in seq(at(fc, "filters")) {
                for vh in seq(path(f, "typed_config.route_config.virtual_hosts")) {
                    vhosts += 1;
                    assert!(
                        vh.get("typed_per_filter_config").is_none(),
                        "virtual host {} carries typed_per_filter_config",
                        s(at(vh, "name"))
                    );
                }
            }
        }
    }
    assert!(vhosts >= 3, "visited only {vhosts} virtual hosts");
    let c = at(http_filter(&d, AUTHZ), "typed_config");
    for k in [
        "filter_enabled",
        "filter_enabled_metadata",
        "deny_at_disable",
    ] {
        assert!(c.get(k).is_none(), "ext_authz must not set {k}");
    }
    let mut per_route = 0;
    for r in all_routes(&d) {
        let Some(cfg) = path(r, "typed_per_filter_config").get(AUTHZ) else {
            continue;
        };
        per_route += 1;
        assert!(
            s(at(cfg, "@type")).ends_with(".ExtAuthzPerRoute"),
            "{cfg:?}"
        );
        assert_eq!(s(at(r, "name")), "control");
        assert_eq!(s(path(r, "route.cluster")), "broker_router");
    }
    assert_eq!(
        per_route, 4,
        "ExtAuthzPerRoute only on the four control routes"
    );
}

#[test]
fn authz_cluster_has_explicit_breakers() {
    let d = doc();
    let t = path(cluster(&d, "authz"), "circuit_breakers.thresholds.0");
    assert_eq!(at(t, "max_connections").as_u64(), Some(1024));
    assert_eq!(at(t, "max_requests").as_u64(), Some(4096));
    assert_eq!(at(t, "max_pending_requests").as_u64(), Some(4096));
}

#[test]
fn health_and_stats_listeners_exclude_the_global_connection_limit_and_http_does_not() {
    let d = doc();
    for n in ["stats", "health"] {
        assert_eq!(
            at(listener(&d, n), "ignore_global_conn_limit"),
            &Value::Bool(true),
            "listener {n}"
        );
    }
    let http = listener(&d, "http");
    assert!(
        http.get("ignore_global_conn_limit").is_none()
            || at(http, "ignore_global_conn_limit") == &Value::Bool(false)
    );
}

#[test]
fn connection_limit_line_is_tagged() {
    let out = render(
        ENVOY_YAML,
        &Overrides {
            conn_limit: Some(8),
            ..Overrides::default()
        },
    );
    let v: Value = serde_yaml::from_str(&out).expect("rendered file parses");
    assert_eq!(
        path(
            &v,
            "overload_manager.resource_monitors.1.typed_config.max_active_downstream_connections"
        )
        .as_u64(),
        Some(8)
    );
    assert!(ENVOY_YAML.contains("max_active_downstream_connections: 1024 # @n:conn_limit"));
    let p = std::panic::catch_unwind(|| {
        render(
            "a: 1024\n",
            &Overrides {
                conn_limit: Some(8),
                ..Overrides::default()
            },
        )
    });
    assert!(p.is_err(), "render must panic when the tag is missing");
}

#[test]
fn overload_manager() {
    let d = doc();
    let o = at(&d, "overload_manager");
    let mon = |n: &str| {
        seq(at(o, "resource_monitors"))
            .iter()
            .find(|m| s(at(m, "name")) == n)
            .unwrap_or_else(|| panic!("monitor {n}"))
    };
    let heap = mon("envoy.resource_monitors.fixed_heap");
    assert_eq!(
        path(heap, "typed_config.max_heap_size_bytes").as_u64(),
        Some(1_342_177_280)
    );
    assert_eq!(1_342_177_280u64, 1280 * 1024 * 1024);
    let conns = mon("envoy.resource_monitors.global_downstream_max_connections");
    assert_eq!(
        path(conns, "typed_config.max_active_downstream_connections").as_u64(),
        Some(1024)
    );
    let action = |n: &str| {
        let a = seq(at(o, "actions"))
            .iter()
            .find(|a| s(at(a, "name")) == n)
            .unwrap_or_else(|| panic!("action {n}"));
        let t = path(a, "triggers.0");
        (
            s(at(t, "name")).to_string(),
            path(t, "threshold.value").as_f64().unwrap(),
        )
    };
    assert_eq!(
        action("envoy.overload_actions.stop_accepting_requests"),
        ("envoy.resource_monitors.fixed_heap".into(), 0.90)
    );
    assert_eq!(
        action("envoy.overload_actions.shrink_heap"),
        ("envoy.resource_monitors.fixed_heap".into(), 0.95)
    );
    assert_eq!(
        action("envoy.overload_actions.reject_incoming_connections"),
        (
            "envoy.resource_monitors.global_downstream_max_connections".into(),
            1.0
        )
    );
}

#[test]
fn admin_is_a_0600_pipe_only() {
    let d = doc();
    let a = at(&d, "admin");
    assert_eq!(s(path(a, "address.pipe.path")), "/sock/admin.sock");
    assert_eq!(path(a, "address.pipe.mode").as_u64(), Some(384));
    assert_eq!(384, 0o600);
    assert!(path(a, "address").get("socket_address").is_none());
}

#[test]
fn stats_listener_routes_only_exact_prometheus_get() {
    let d = doc();
    let l = listener(&d, "stats");
    assert_eq!(
        path(l, "address.socket_address.port_value").as_u64(),
        Some(9006)
    );
    let rs = seq(path(hcm(l), "route_config.virtual_hosts.0.routes"));
    let proxied: Vec<&Value> = rs.iter().filter(|r| r.get("route").is_some()).collect();
    assert_eq!(proxied.len(), 1);
    let m = at(proxied[0], "match");
    assert_eq!(s(at(m, "path")), "/stats/prometheus");
    assert!(m.get("prefix").is_none() && m.get("safe_regex").is_none());
    assert_eq!(s(path(m, "headers.0.name")), ":method");
    assert_eq!(s(path(m, "headers.0.string_match.exact")), "GET");
    assert_eq!(s(path(proxied[0], "route.cluster")), "admin_local");
    let rest = rs.iter().find(|r| r.get("route").is_none()).unwrap();
    assert_eq!(path(rest, "direct_response.status").as_u64(), Some(404));
}

#[test]
fn ports_match_the_plan() {
    let d = doc();
    let port = |n: &str| path(listener(&d, n), "address.socket_address.port_value").as_u64();
    assert_eq!(port("http"), Some(8443));
    assert_eq!(port("stats"), Some(9006));
    assert_eq!(port("health"), Some(9007));
    assert_eq!(seq(path(&d, "static_resources.listeners")).len(), 3);
    let ep = |n: &str| {
        path(
            cluster(&d, n),
            "load_assignment.endpoints.0.lb_endpoints.0.endpoint.address.socket_address",
        )
        .clone()
    };
    assert_eq!(at(&ep("authz"), "port_value").as_u64(), Some(18081));
    assert_eq!(s(at(&ep("authz"), "address")), "127.0.0.1");
    assert_eq!(at(&ep("broker_router"), "port_value").as_u64(), Some(18443));
    assert_eq!(s(at(&ep("broker_router"), "address")), "127.0.0.1");
}

#[test]
fn every_tag_renders_and_a_missing_tag_panics() {
    let o = Overrides {
        addr_bind: Some("127.0.0.1".into()),
        port_http: Some(1),
        port_stats: Some(2),
        port_health: Some(3),
        port_authz: Some(4),
        port_router: Some(5),
        path_roots: Some("/r/ca.pem".into()),
        path_admin: Some("/a.sock".into()),
        mode_admin: Some(438),
        secs_idle: Some("1s".into()),
        secs_public_idle: Some("2s".into()),
        secs_stream_idle: Some("3s".into()),
        bytes_heap: Some(7),
        conn_limit: Some(9),
        ..Overrides::default()
    };
    let out = render(ENVOY_YAML, &o);
    let v: Value = serde_yaml::from_str(&out).expect("rendered file parses");
    assert_eq!(path(&v, "admin.address.pipe.mode").as_u64(), Some(438));
    assert_eq!(
        path(
            &v,
            "overload_manager.resource_monitors.0.typed_config.max_heap_size_bytes"
        )
        .as_u64(),
        Some(7)
    );
    // Every tag in the file is one the renderer knows: rendering with all of them leaves none unmatched.
    let known = [
        "addr:bind",
        "port:http",
        "port:stats",
        "port:health",
        "port:authz",
        "port:router",
        "path:roots",
        "path:admin",
        "mode:admin",
        "secs:idle",
        "secs:public_idle",
        "secs:stream_idle",
        "bytes:heap",
        "n:conn_limit",
        "secs:overload_refresh",
    ];
    for line in ENVOY_YAML.lines().filter(|l| l.contains(" # @")) {
        let tag = line.rsplit(" # @").next().unwrap();
        assert!(known.contains(&tag), "unknown tag @{tag}");
    }
    let p = std::panic::catch_unwind(|| {
        render(
            "a: 1 # @port:http\n",
            &Overrides {
                port_stats: Some(1),
                ..Overrides::default()
            },
        )
    });
    assert!(p.is_err(), "render must panic on a missing tag");
}

#[test]
fn file_timeouts_equal_the_shared_constants() {
    assert_eq!(PUBLIC_CONNECT.as_secs(), 10);
    assert_eq!(PUBLIC_READ_GAP.as_secs(), 60);
    assert_eq!(PIPE_IDLE.as_secs(), 300);
    assert_eq!(NON_PUBLIC_CONNECT.as_secs(), 127);
    let d = doc();
    // the tagged production values in the file are the constants (route/cluster checks above pin the rest)
    assert_eq!(
        dur(at(hcm(listener(&d, "http")), "stream_idle_timeout")),
        PIPE_IDLE.as_secs()
    );
}

/// A throwaway self-signed CA: the `tls*` clusters load `/roots/ca.pem`, and Envoy refuses an empty file.
fn root_pem() -> String {
    let key = rcgen::KeyPair::generate().expect("key");
    let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
    p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    p.self_signed(&key).expect("cert").pem()
}

#[test]
#[ignore = "docker: runs `envoy --mode validate` in the pinned image"]
fn envoy_validates_the_production_file() {
    kubeclaw_broker::envoy::testkit::docker_available().expect("docker and the pinned image");
    let out =
        validate_config(ENVOY_YAML, &root_pem()).map_err(|e| format!("validate failed:\n{e}"));
    let out = out.unwrap();
    assert!(
        out.contains("OK") || out.is_empty(),
        "unexpected validate output: {out}"
    );
}

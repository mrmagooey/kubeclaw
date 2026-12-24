//! The request headers the decision removes before the upstream sees the request.

use std::collections::HashSet;

use axum::http::{header, HeaderMap, HeaderName};
use kubeclaw_proto::TOKEN_HEADER;

use super::Mode;

/// The names to remove from the client's request headers: `Host`, the capability token and any client
/// `Authorization` always; every header whose name starts with `x-envoy-` and the internal routing names
/// `x-kubeclaw-cluster` and `x-kubeclaw-slot` (R10; every other `x-kubeclaw-*` header and `x-request-id` are
/// forwarded); every name listed in ANY `Connection` value (R10). For every mode but WebSocket also the hop-by-hop
/// set and every `Sec-WebSocket-*` header (a WebSocket handshake to the upstream is built fresh and needs them, so
/// there the `Connection` rule never names `Upgrade`, `Connection` or `Sec-WebSocket-*`). CONNECT forwards no client
/// headers, so it has no list. Order is stable: the fixed names, then the computed ones sorted by name.
pub(crate) fn removal_list(headers: &HeaderMap, mode: Mode) -> Vec<HeaderName> {
    if mode == Mode::Connect {
        return Vec::new();
    }
    let mut names = vec![
        header::HOST,
        HeaderName::from_static(TOKEN_HEADER),
        header::AUTHORIZATION,
    ];
    let fixed: HashSet<HeaderName> = names.iter().cloned().collect();
    let mut computed: HashSet<HeaderName> = routing_prefixed(headers);
    computed.extend(connection_nominated(headers));
    if mode == Mode::WebSocket {
        computed.retain(|n| !is_handshake_header(n));
    } else {
        computed.extend(crate::proxy::strip_hop_by_hop_and_ws_header_names(headers));
    }
    let mut computed: Vec<HeaderName> = computed
        .into_iter()
        .filter(|n| !fixed.contains(n))
        .collect();
    computed.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    names.extend(computed);
    names
}

/// When a request rule applies, the method-override headers the client sent are removed from the forwarded request (an
/// API could otherwise read a method the rule never saw). Appends only names the request carries and the list lacks.
pub(crate) fn remove_method_overrides(headers: &HeaderMap, remove: &mut Vec<HeaderName>) {
    for name in super::requests::METHOD_OVERRIDE_HEADERS {
        let name = HeaderName::from_static(name);
        if headers.contains_key(&name) && !remove.contains(&name) {
            remove.push(name);
        }
    }
}

/// Client headers the plane routes on: removed so a workload cannot steer a request.
const INTERNAL_ROUTING: [&str; 2] = ["x-kubeclaw-cluster", "x-kubeclaw-slot"];

/// Every client header named `x-envoy-*`, plus the internal routing names (header names are already lowercase).
fn routing_prefixed(headers: &HeaderMap) -> HashSet<HeaderName> {
    headers
        .keys()
        .filter(|n| n.as_str().starts_with("x-envoy-") || INTERNAL_ROUTING.contains(&n.as_str()))
        .cloned()
        .collect()
}

/// The names listed in every `Connection` value: comma split, trimmed, case-insensitive; tokens that are not valid
/// header names are ignored.
fn connection_nominated(headers: &HeaderMap) -> HashSet<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::try_from(t.trim()).ok())
        .collect()
}

fn is_handshake_header(name: &HeaderName) -> bool {
    name == header::UPGRADE
        || name == header::CONNECTION
        || name.as_str().starts_with("sec-websocket-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn map(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn path_mode_removes_fixed_hop_by_hop_and_connection_named_headers() {
        let h = map(&[
            ("connection", "x-drop-me, close"),
            ("x-drop-me", "1"),
            ("x-keep", "1"),
            ("sec-websocket-key", "k"),
        ]);
        let list = removal_list(&h, Mode::Path);
        let words: Vec<&str> = list.iter().map(|n| n.as_str()).collect();
        for want in [
            "host",
            "x-kubeclaw-token",
            "authorization",
            "connection",
            "upgrade",
            "x-drop-me",
            "sec-websocket-key",
        ] {
            assert!(words.contains(&want), "{want} missing from {words:?}");
        }
        assert!(!words.contains(&"x-keep"));
    }

    #[test]
    fn forwarded_and_referer_are_not_removed_on_any_http_mode() {
        let h = map(&[
            ("forwarded", "for=1.2.3.4"),
            ("referer", "https://caller.test/"),
            ("x-forwarded-for", "1.2.3.4"),
        ]);
        for mode in [Mode::Path, Mode::Connect, Mode::WebSocket] {
            let words: Vec<String> = removal_list(&h, mode)
                .iter()
                .map(|n| n.to_string())
                .collect();
            for kept in ["forwarded", "referer", "x-forwarded-for"] {
                assert!(!words.contains(&kept.to_string()), "{kept} in {words:?}");
            }
        }
    }

    #[test]
    fn websocket_mode_keeps_the_handshake_headers() {
        let h = map(&[("connection", "upgrade"), ("sec-websocket-key", "k")]);
        let words: Vec<String> = removal_list(&h, Mode::WebSocket)
            .iter()
            .map(|n| n.to_string())
            .collect();
        assert_eq!(words, ["host", "x-kubeclaw-token", "authorization"]);
    }

    fn words(h: &HeaderMap, mode: Mode) -> Vec<String> {
        removal_list(h, mode)
            .iter()
            .map(|n| n.to_string())
            .collect()
    }

    #[test]
    fn removal_strips_x_envoy_prefix_and_internal_routing_names() {
        let mut h = HeaderMap::new();
        for k in [
            "X-Kubeclaw-Cluster",
            "X-Kubeclaw-Slot",
            "X-ENVOY-Foo",
            "x-envoy-original-dst-host",
        ] {
            h.append(
                HeaderName::try_from(k).unwrap(),
                HeaderValue::from_static("1"),
            );
        }
        h.append(
            HeaderName::from_static("x-kubeclawx"),
            HeaderValue::from_static("1"),
        );
        for mode in [Mode::Path, Mode::WebSocket] {
            let w = words(&h, mode);
            for want in [
                "x-kubeclaw-cluster",
                "x-kubeclaw-slot",
                "x-envoy-foo",
                "x-envoy-original-dst-host",
            ] {
                assert!(w.contains(&want.to_string()), "{want} in {w:?}");
            }
            assert!(!w.contains(&"x-kubeclawx".to_string()), "{w:?}");
        }
    }

    #[test]
    fn removal_keeps_application_x_kubeclaw_headers() {
        let h = map(&[("x-kubeclaw-delegation", "d"), ("x-kubeclaw-anything", "1")]);
        for mode in [Mode::Path, Mode::WebSocket] {
            let w = words(&h, mode);
            assert!(!w.contains(&"x-kubeclaw-delegation".to_string()), "{w:?}");
            assert!(!w.contains(&"x-kubeclaw-anything".to_string()), "{w:?}");
        }
    }

    #[test]
    fn removal_keeps_x_request_id() {
        let h = map(&[("x-request-id", "abc"), ("x-envoy-foo", "1")]);
        for mode in [Mode::Path, Mode::WebSocket] {
            assert!(!words(&h, mode).contains(&"x-request-id".to_string()));
        }
    }

    #[test]
    fn removal_reads_every_connection_value() {
        let h = map(&[("connection", "close"), ("connection", "x-drop-me")]);
        for mode in [Mode::Path, Mode::WebSocket] {
            assert!(
                words(&h, mode).contains(&"x-drop-me".to_string()),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn connection_tokens_trimmed_mixed_case_and_invalid_ignored() {
        let h = map(&[("connection", "X-Drop-Me , close, a b, ,")]);
        let w = words(&h, Mode::Path);
        assert!(w.contains(&"x-drop-me".to_string()), "{w:?}");
        assert!(w.contains(&"close".to_string()), "{w:?}");
        assert!(!w.iter().any(|n| n.contains(' ') || n.is_empty()), "{w:?}");
    }

    #[test]
    fn duplicate_token_header_all_copies_removed() {
        let mut h = map(&[
            ("x-kubeclaw-token", "a"),
            ("x-kubeclaw-token", "b"),
            ("x-keep", "1"),
        ]);
        for n in removal_list(&h.clone(), Mode::Path) {
            h.remove(&n);
        }
        assert!(h.get("x-kubeclaw-token").is_none());
        assert!(h.get("x-keep").is_some());
    }

    #[test]
    fn websocket_keeps_upgrade_connection_and_sec_websocket_handshake_headers_out_of_the_connection_rule(
    ) {
        let h = map(&[
            ("connection", "Upgrade, sec-websocket-key, x-drop-me"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "k"),
        ]);
        let w = words(&h, Mode::WebSocket);
        for kept in ["upgrade", "connection", "sec-websocket-key"] {
            assert!(!w.contains(&kept.to_string()), "{kept} in {w:?}");
        }
        assert!(w.contains(&"x-drop-me".to_string()), "{w:?}");
    }

    #[test]
    fn connect_mode_has_no_header_lists() {
        let h = map(&[("connection", "x-drop-me"), ("x-envoy-foo", "1")]);
        assert!(removal_list(&h, Mode::Connect).is_empty());
    }
}

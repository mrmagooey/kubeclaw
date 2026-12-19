//! The request headers the decision removes before the upstream sees the request.

use std::collections::HashSet;

use axum::http::{header, HeaderMap, HeaderName};
use kubeclaw_proto::TOKEN_HEADER;

use super::Mode;

/// The names to remove from the client's request headers: `Host`, the capability token and any client
/// `Authorization` always; for every mode but WebSocket also the hop-by-hop set, every `Sec-WebSocket-*` header and
/// the names the first `Connection` value lists (a WebSocket handshake to the upstream is built fresh and needs
/// them). Order is stable: the fixed names, then the computed ones sorted by name.
pub(crate) fn removal_list(headers: &HeaderMap, mode: Mode) -> Vec<HeaderName> {
    let mut names = vec![
        header::HOST,
        HeaderName::from_static(TOKEN_HEADER),
        header::AUTHORIZATION,
    ];
    if mode == Mode::WebSocket {
        return names;
    }
    let fixed: HashSet<HeaderName> = names.iter().cloned().collect();
    let mut hop: Vec<HeaderName> = crate::proxy::strip_hop_by_hop_and_ws_header_names(headers)
        .into_iter()
        .filter(|n| !fixed.contains(n))
        .collect();
    hop.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    names.extend(hop);
    names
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
}

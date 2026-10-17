//! Header allowlists for the proxy. Anything not listed is dropped.

use crate::credential::UpstreamToken;
use http::{header::AUTHORIZATION, HeaderMap, HeaderName};

/// Request headers forwarded upstream (lowercase).
pub const INBOUND_ALLOW: &[&str] = &[
    "accept",
    "content-type",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
];

/// Response headers returned downstream (lowercase).
pub const RESPONSE_ALLOW: &[&str] = &["content-type", "mcp-session-id"];

fn copy_allowed(src: &HeaderMap, allow: &[&'static str], out: &mut HeaderMap) {
    for name in allow {
        let name = HeaderName::from_static(name);
        for v in src.get_all(&name) {
            out.append(name.clone(), v.clone());
        }
    }
}

/// Build the upstream request headers: allowlisted entries plus the upstream bearer.
pub fn upstream_request_headers(incoming: &HeaderMap, upstream: &UpstreamToken) -> HeaderMap {
    let mut out = HeaderMap::new();
    copy_allowed(incoming, INBOUND_ALLOW, &mut out);
    out.insert(AUTHORIZATION, upstream.header_value().clone());
    out
}

/// Filter upstream response headers down to `RESPONSE_ALLOW`.
pub fn downstream_response_headers(upstream: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    copy_allowed(upstream, RESPONSE_ALLOW, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{read_upstream_token, UpstreamToken};

    fn tok(s: &str) -> UpstreamToken {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tok");
        std::fs::write(&p, s).unwrap();
        read_upstream_token(&p).unwrap()
    }

    #[test]
    fn only_allowlisted_headers_and_the_upstream_bearer_are_forwarded() {
        let mut h = http::HeaderMap::new();
        for (k, v) in [
            ("Accept", "application/json, text/event-stream"),
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", "s1"),
            ("MCP-Protocol-Version", "2025-06-18"),
            ("Last-Event-ID", "7"),
            ("Authorization", "Bearer kubeclaw.jwt"),
            ("x-kubeclaw-delegation", "d"),
            ("X-KubeClaw-Future", "f"),
            ("Cookie", "c=1"),
            ("Host", "evil"),
            ("Origin", "o"),
            ("Connection", "keep-alive"),
            ("Transfer-Encoding", "chunked"),
        ] {
            h.append(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        let tok = tok("up-token");
        let out = upstream_request_headers(&h, &tok);
        let mut names: Vec<_> = out.keys().map(|k| k.as_str().to_string()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "accept",
                "authorization",
                "content-type",
                "last-event-id",
                "mcp-protocol-version",
                "mcp-session-id"
            ]
        );
        assert_eq!(out["authorization"], "Bearer up-token");
        let auths: Vec<_> = out.get_all("authorization").iter().collect();
        assert_eq!(auths, ["Bearer up-token"]);
    }

    #[test]
    fn multi_value_headers_are_all_forwarded_in_order() {
        let mut h = http::HeaderMap::new();
        h.append("accept", "application/json".parse().unwrap());
        h.append("accept", "text/event-stream".parse().unwrap());
        let out = upstream_request_headers(&h, &tok("t"));
        let accepts: Vec<_> = out.get_all("accept").iter().collect();
        assert_eq!(accepts, ["application/json", "text/event-stream"]);
    }

    #[test]
    fn response_keeps_only_content_type_and_session() {
        let mut h = http::HeaderMap::new();
        h.insert("content-type", "text/event-stream".parse().unwrap());
        h.insert("mcp-session-id", "s1".parse().unwrap());
        h.insert("set-cookie", "x".parse().unwrap());
        h.insert("www-authenticate", "Bearer".parse().unwrap());
        let out = downstream_response_headers(&h);
        assert_eq!(out.len(), 2);
        assert_eq!(out["mcp-session-id"], "s1");
        assert_eq!(out["content-type"], "text/event-stream");
    }
}

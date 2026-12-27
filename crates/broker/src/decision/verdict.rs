//! The decision's output: either an `Allow` carrying everything the data plane needs, or a `Deny` carrying the
//! exact refusal to send.

use std::fmt;
use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use super::job::JobRef;
use crate::catalog::UpstreamScheme;
use crate::connect::TunnelPermit;
use crate::egress_report::{Actor, Reason};

/// `target` with its query replaced by `?<redacted>`: a credential may be stamped (or sent by a client) in the query.
pub(crate) fn redact_query(target: &str) -> String {
    match target.split_once('?') {
        Some((path, _)) => format!("{path}?<redacted>"),
        None => target.to_string(),
    }
}

/// The outcome of one decision.
#[derive(Debug)]
pub enum Verdict {
    Allow(Box<Allow>),
    Deny(Deny),
}

/// Which route the request took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Static,
    Public,
    Dynamic,
    Tunnel,
    PublicConnect,
    WebSocket,
}

/// How the data plane talks to the upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Plain,
    Tls,
    Tcp,
}

/// Which timeout set the data plane applies. `Public` is connect 10 s, read gap 60 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutClass {
    None,
    Public,
}

/// Which concurrency counter a slot was taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapKind {
    Tunnel,
    WebSocket,
    PublicConnect,
}

/// A concurrency slot taken during the decision. Dropping it (dial failure, a verdict dropped without dialling)
/// returns the slot.
pub struct CapSlot {
    pub kind: CapKind,
    pub key: String,
    pub permit: TunnelPermit,
}

impl fmt::Debug for CapSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapSlot")
            .field("kind", &self.kind)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// What the data-plane audit calls need: the dest string each mode prints and the kind word.
#[derive(Debug, Clone)]
pub struct AuditCtx {
    pub who: Option<Actor>,
    pub entry_label: String,
    pub dest: String,
    pub kind: String,
    /// Set for a dynamic service request: what `dynamic_audit_text` prints besides the actor and destination.
    pub dynamic: Option<DynamicAudit>,
}

/// The identity of a dynamic service request: the service id, its owner and the token's `pri` claim.
#[derive(Debug, Clone)]
pub struct DynamicAudit {
    pub svc: uuid::Uuid,
    pub owner: Option<uuid::Uuid>,
    pub pri: String,
}

/// The decision to proceed: where to dial, what to stamp, what to strip.
pub struct Allow {
    pub route: Route,
    pub entry_id: String,
    pub actor: Option<Actor>,
    /// Every address that survived the mode's policy, in the order the Rust plane tries them.
    pub dial: Vec<SocketAddr>,
    pub scheme: Scheme,
    pub authority: String,
    pub path_and_query: String,
    /// Header values here may be secrets: `Debug` redacts them.
    pub set_headers: Vec<(HeaderName, HeaderValue)>,
    pub remove_headers: Vec<HeaderName>,
    /// The rewritten body, when a body position changed it. `Debug` redacts it.
    pub body: Option<Bytes>,
    /// The decision needs the request body and was given none; no secret was read.
    pub needs_body: bool,
    pub cap: Option<CapSlot>,
    pub timeout: TimeoutClass,
    pub audit: AuditCtx,
    /// The Job the token belongs to, when it is a Job token that passed the job gate.
    pub job: Option<JobRef>,
}

impl fmt::Debug for Allow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set_names: Vec<&str> = self.set_headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Allow")
            .field("route", &self.route)
            .field("entry_id", &self.entry_id)
            .field("actor", &self.actor)
            .field("dial", &self.dial)
            .field("scheme", &self.scheme)
            .field("authority", &self.authority)
            .field("path_and_query", &redact_query(&self.path_and_query))
            .field("set_headers", &set_names)
            .field("remove_headers", &self.remove_headers)
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .field("needs_body", &self.needs_body)
            .field("cap", &self.cap)
            .field("timeout", &self.timeout)
            .field("audit", &self.audit)
            .field("job", &self.job)
            .finish()
    }
}

impl Allow {
    /// The request headers to send: `headers` without every name in `remove_headers`, with every name in
    /// `set_headers` replaced by exactly the values listed.
    pub fn apply_headers(&self, headers: &HeaderMap) -> HeaderMap {
        let mut out = headers.clone();
        for name in &self.remove_headers {
            out.remove(name);
        }
        for (name, _) in &self.set_headers {
            out.remove(name);
        }
        for (name, value) in &self.set_headers {
            out.append(name.clone(), value.clone());
        }
        out
    }

    /// The `Host` / `:authority` the upstream must see: the entry's own host, with `:port` unless it is the scheme's
    /// default (443 for TLS, 80 for plain). Never the client's `Host`, never the dialled address. A `Tcp` verdict
    /// has no default port and keeps it.
    pub fn host_header(&self) -> String {
        let Some((host, port)) = self.authority.rsplit_once(':') else {
            return self.authority.clone();
        };
        let Ok(port) = port.parse::<u16>() else {
            return self.authority.clone();
        };
        match self.scheme {
            Scheme::Tls => crate::websocket::host_header_value(host, port, UpstreamScheme::Https),
            Scheme::Plain => crate::websocket::host_header_value(host, port, UpstreamScheme::Http),
            Scheme::Tcp => self.authority.clone(),
        }
    }

    /// Whether the decision was made for a task-scoped token. A scoped request never shares a pin board entry or a pooled
    /// connection with any other request: its dial list was filtered by the scope and only that list may be dialled.
    pub fn is_scoped(&self) -> bool {
        self.actor
            .as_ref()
            .is_some_and(|a| !a.scope_root.is_empty())
    }

    /// The host part of `authority` (the name the client resolves, the key of its pin).
    pub fn dial_host(&self) -> &str {
        self.authority
            .rsplit_once(':')
            .map_or(self.authority.as_str(), |(host, _)| host)
    }
}

/// The response body of a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyBody {
    Empty,
    Text(&'static str),
    Coded {
        code: &'static str,
        text: &'static str,
    },
}

/// The decision to refuse: the exact response and the egress reason. `Debug` prints header names only.
pub struct Deny {
    pub status: StatusCode,
    pub body: DenyBody,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub reason: Reason,
    /// The metrics `entry` label when the refusal came after the entry was chosen (a capped public or tcp CONNECT);
    /// `None` keeps the handler's own label.
    pub entry_label: Option<String>,
}

impl fmt::Debug for Deny {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Deny")
            .field("status", &self.status)
            .field("body", &self.body)
            .field("headers", &names)
            .field("reason", &self.reason)
            .finish()
    }
}

/// Writes one operator log line the way `proxy::opaque_error` does (stderr and the test sink).
fn log_detail_line(log_detail: impl fmt::Display) {
    let line = format!("kubeclaw-broker: {log_detail}");
    if let Some(sink) = crate::proxy::LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

impl Deny {
    /// A fixed public message, the detail going to the operator log only (`proxy::opaque_error`).
    pub fn opaque(
        status: StatusCode,
        log_detail: impl fmt::Display,
        public: &'static str,
        reason: Reason,
    ) -> Deny {
        log_detail_line(log_detail);
        Deny::text(status, public, reason)
    }

    /// A fixed public message with nothing logged.
    pub fn text(status: StatusCode, public: &'static str, reason: Reason) -> Deny {
        Deny {
            status,
            body: DenyBody::Text(public),
            headers: Vec::new(),
            reason,
            entry_label: None,
        }
    }

    /// A coded refusal (`proxy::coded_refusal`), the detail going to the operator log.
    pub fn coded(
        status: StatusCode,
        code: &'static str,
        text: &'static str,
        log_detail: impl fmt::Display,
        reason: Reason,
    ) -> Deny {
        log_detail_line(log_detail);
        Deny {
            status,
            body: DenyBody::Coded { code, text },
            headers: Vec::new(),
            reason,
            entry_label: None,
        }
    }

    /// A refusal with no body.
    pub fn empty(status: StatusCode, reason: Reason) -> Deny {
        Deny {
            status,
            body: DenyBody::Empty,
            headers: Vec::new(),
            reason,
            entry_label: None,
        }
    }

    /// The same refusal with no body (a CONNECT answer); status, headers and reason are kept.
    pub fn without_body(mut self) -> Deny {
        self.body = DenyBody::Empty;
        self
    }

    /// Names the chosen entry for the metrics label.
    pub fn with_entry_label(mut self, entry: &str) -> Deny {
        self.entry_label = Some(entry.to_string());
        self
    }

    /// The response the handler sends.
    pub fn into_response(self) -> Response {
        let mut response = match self.body {
            DenyBody::Empty => self.status.into_response(),
            DenyBody::Text(text) => (self.status, text).into_response(),
            DenyBody::Coded { code, text } => crate::proxy::coded_refusal(self.status, code, text),
        };
        for (name, value) in self.headers {
            response.headers_mut().append(name, value);
        }
        response
    }
}

/// A fixture Allow for the unit tests of this module and its siblings.
#[cfg(test)]
pub(crate) fn sample_allow() -> Allow {
    let secret = HeaderValue::from_static("Bearer sk-secret");
    Allow {
        route: Route::Static,
        entry_id: "e".into(),
        actor: None,
        dial: vec![],
        scheme: Scheme::Tls,
        authority: "example.test:443".into(),
        path_and_query: "/".into(),
        set_headers: vec![(axum::http::header::AUTHORIZATION, secret)],
        remove_headers: vec![],
        body: Some(Bytes::from_static(b"{\"k\":\"sk-secret\"}")),
        needs_body: false,
        job: None,
        cap: None,
        timeout: TimeoutClass::None,
        audit: AuditCtx {
            who: None,
            entry_label: "e".into(),
            dest: "d".into(),
            kind: "k".into(),
            dynamic: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    #[test]
    fn host_header_drops_the_scheme_default_port_and_keeps_others() {
        let with = |scheme, authority: &str| Allow {
            scheme,
            authority: authority.into(),
            ..sample_allow()
        };
        assert_eq!(with(Scheme::Tls, "a.test:443").host_header(), "a.test");
        assert_eq!(with(Scheme::Plain, "a.test:80").host_header(), "a.test");
        assert_eq!(
            with(Scheme::Tls, "a.test:8443").host_header(),
            "a.test:8443"
        );
        assert_eq!(
            with(Scheme::Plain, "a.test:443").host_header(),
            "a.test:443"
        );
        assert_eq!(with(Scheme::Tls, "a.test:80").host_header(), "a.test:80");
        assert_eq!(
            with(Scheme::Plain, "svc.ns:8080").host_header(),
            "svc.ns:8080"
        );
        assert_eq!(with(Scheme::Tcp, "a.test:443").host_header(), "a.test:443");
        assert_eq!(with(Scheme::Tls, "[::1]:443").host_header(), "[::1]");
    }

    #[test]
    fn allow_debug_redacts_secret_values() {
        let allow = sample_allow();
        let text = format!("{allow:?}");
        assert!(!text.contains("sk-secret"), "{text}");
        assert!(!text.contains("Bearer"), "{text}");
        let verdict = format!("{:?}", Verdict::Allow(Box::new(sample_allow())));
        assert!(!verdict.contains("sk-secret"), "{verdict}");
    }

    #[test]
    fn allow_debug_redacts_a_query_position_secret() {
        let mut allow = sample_allow();
        allow.path_and_query = "/v1/x?api_key=sk-query-secret&b=2".into();
        let text = format!("{allow:?}");
        assert!(!text.contains("sk-query-secret"), "{text}");
        assert!(text.contains("/v1/x?<redacted>"), "{text}");
        allow.audit.dest = "example.test:443".into();
        allow.cap = None;
        assert!(!format!("{:?}", allow.audit).contains("sk-"));
        let plain = Allow {
            path_and_query: "/plain".into(),
            ..sample_allow()
        };
        assert!(format!("{plain:?}").contains("\"/plain\""));
    }

    #[test]
    fn cap_slot_debug_has_no_permit_or_secret() {
        let concurrency = std::sync::Arc::new(crate::connect::TunnelConcurrency::default());
        let slot = CapSlot {
            kind: CapKind::Tunnel,
            key: "entry-1".into(),
            permit: crate::connect::TunnelConcurrency::try_acquire(&concurrency, "entry-1")
                .unwrap(),
        };
        let text = format!("{slot:?}");
        assert!(text.contains("entry-1"), "{text}");
        assert!(!text.contains("permit"), "{text}");
    }

    #[test]
    fn deny_debug_prints_header_names_only() {
        let mut deny = Deny::text(StatusCode::FORBIDDEN, "no", Reason::NotAdmitted);
        deny.headers.push((
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("sk-secret"),
        ));
        let text = format!("{deny:?}");
        assert!(text.contains("www-authenticate"), "{text}");
        assert!(!text.contains("sk-secret"), "{text}");
    }

    #[test]
    fn apply_headers_removes_then_replaces() {
        let mut allow = sample_allow();
        allow.remove_headers = vec![header::HOST];
        let mut input = HeaderMap::new();
        input.insert(header::HOST, HeaderValue::from_static("h"));
        input.append(header::AUTHORIZATION, HeaderValue::from_static("client-1"));
        input.append(header::AUTHORIZATION, HeaderValue::from_static("client-2"));
        input.insert("x-keep", HeaderValue::from_static("k"));
        let out = allow.apply_headers(&input);
        assert!(!out.contains_key(header::HOST));
        let auth: Vec<_> = out.get_all(header::AUTHORIZATION).iter().collect();
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0], "Bearer sk-secret");
        assert_eq!(out.get("x-keep").unwrap(), "k");
    }

    #[test]
    fn deny_opaque_logs_exactly_what_proxy_opaque_error_logs() {
        let sink = crate::proxy::LOG_LINES.get_or_init(Default::default);
        let before = sink.lock().unwrap().len();
        let _ = crate::proxy::opaque_error(
            StatusCode::BAD_GATEWAY,
            "same detail 7",
            "upstream request failed",
        );
        let _ = Deny::opaque(
            StatusCode::BAD_GATEWAY,
            "same detail 7",
            "upstream request failed",
            Reason::UpstreamError,
        );
        let lines = sink.lock().unwrap();
        let ours: Vec<&String> = lines[before..]
            .iter()
            .filter(|l| l.contains("same detail 7"))
            .collect();
        assert_eq!(ours.len(), 2, "{ours:?}");
        assert_eq!(ours[0], ours[1]);
        assert_eq!(ours[0], "kubeclaw-broker: same detail 7");
    }

    async fn body_of(response: Response) -> (StatusCode, Option<String>, Vec<u8>) {
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, content_type, bytes.to_vec())
    }

    #[tokio::test]
    async fn deny_into_response_shapes() {
        let (status, _, body) =
            body_of(Deny::empty(StatusCode::FORBIDDEN, Reason::NotAdmitted).into_response()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.is_empty());

        let (status, _, body) = body_of(
            Deny::text(StatusCode::BAD_GATEWAY, "bad", Reason::UpstreamError).into_response(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, b"bad");

        let coded = Deny::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "some_code",
            "some text",
            "detail for the log",
            Reason::NoCredential,
        );
        let (status, content_type, body) = body_of(coded.into_response()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(content_type.as_deref(), Some("application/json"));
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"error": "some text", "code": "some_code"})
        );
    }
}

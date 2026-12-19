//! The decision's output: either an `Allow` carrying everything the data plane needs, or a `Deny` carrying the
//! exact refusal to send.

use std::fmt;
use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::connect::TunnelPermit;
use crate::egress_report::{Actor, Reason};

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
            .field("path_and_query", &self.path_and_query)
            .field("set_headers", &set_names)
            .field("remove_headers", &self.remove_headers)
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .field("needs_body", &self.needs_body)
            .field("cap", &self.cap)
            .field("timeout", &self.timeout)
            .field("audit", &self.audit)
            .finish()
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

/// The decision to refuse: the exact response and the egress reason.
#[derive(Debug)]
pub struct Deny {
    pub status: StatusCode,
    pub body: DenyBody,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub reason: Reason,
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
        }
    }

    /// A refusal with no body.
    pub fn empty(status: StatusCode, reason: Reason) -> Deny {
        Deny {
            status,
            body: DenyBody::Empty,
            headers: Vec::new(),
            reason,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    fn sample_allow() -> Allow {
        let secret = HeaderValue::from_static("Bearer sk-secret");
        Allow {
            route: Route::Static,
            entry_id: "e".into(),
            actor: None,
            dial: vec![],
            scheme: Scheme::Tls,
            authority: "example.test:443".into(),
            path_and_query: "/".into(),
            set_headers: vec![(header::AUTHORIZATION, secret)],
            remove_headers: vec![],
            body: Some(Bytes::from_static(b"{\"k\":\"sk-secret\"}")),
            needs_body: false,
            cap: None,
            timeout: TimeoutClass::None,
            audit: AuditCtx {
                who: None,
                entry_label: "e".into(),
                dest: "d".into(),
                kind: "k".into(),
            },
        }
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

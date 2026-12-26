//! The ext_authz adapter (N3, spec 5.2 to 5.5): Envoy `CheckRequest` -> `RequestMeta` -> `decide` -> `CheckResponse`.
//!
//! Nothing here decides policy. The decision module is the only place that does; this file translates. Two rules bind
//! every line: the request path and query can carry a query-stamped secret, so they are never logged, formatted or
//! stored; and a `CheckResponse`, `OkHttpResponse` or `DeniedHttpResponse` is never formatted at all (prost's derived
//! `Debug` prints header values and paths).

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use tonic::{Request, Response, Status};

use super::api::envoy::config::core::v3::{
    header_value_option::HeaderAppendAction, HeaderValue as ProtoHeaderValue, HeaderValueOption,
};
use super::api::envoy::r#type::v3::HttpStatus;
use super::api::envoy::service::auth::v3::attribute_context::HttpRequest;
use super::api::envoy::service::auth::v3::authorization_server::Authorization;
use super::api::envoy::service::auth::v3::check_response::HttpResponse;
use super::api::envoy::service::auth::v3::{
    CheckRequest, CheckResponse, DeniedHttpResponse, OkHttpResponse,
};
use super::api::google::rpc::Status as RpcStatus;
use super::slots::{SlotAudit, SlotBook, SlotInfo};
use crate::decision::{
    decide, is_websocket_handshake, metrics_entry, Allow, Cluster, DecisionCtx, Deny, DenyBody,
    Mode, RequestMeta, Route, Scheme, Verdict,
};
use crate::egress_report::{Actor, Reason};
use crate::metrics::Outcome;
use crate::proxy::AppState;

/// The dynamic-metadata field the slot value travels in (`testkit::SLOT_CARRIER == DynamicMetadata`): ext_authz
/// files it under `envoy.filters.http.ext_authz` and the access log reads it back from there.
pub const SLOT_FIELD: &str = "slot";
/// gRPC `PERMISSION_DENIED`: the status of every deny.
const GRPC_PERMISSION_DENIED: i32 = 7;
/// The body of a refusal for a credential position this plane cannot stamp.
pub const UNSUPPORTED_POSITION_BODY: &str = "credential position not supported by this data plane";
/// The body of the 502 for an upstream URL the Rust plane's client would refuse to send.
const UPSTREAM_FAILED_BODY: &str = "upstream request failed";

/// Whether the Rust plane's ingress (hyper, then `http::Uri`) refuses this request target before any handler runs.
/// Measured against the Rust plane for every byte value in the path, in the query and at the end of the target
/// (`conformance/egress/tests/rust_plane_targets.rs`): it answers 400 with an empty body exactly when this is true.
pub fn ingress_refuses(target: &[u8]) -> bool {
    Uri::from_maybe_shared(Bytes::copy_from_slice(target)).is_err()
}

/// What hyper answers for a request line it cannot parse: 400, empty body. The reason is never reported (the Rust
/// plane writes no audit line and counts no request for it either).
fn malformed() -> Deny {
    Deny::empty(StatusCode::BAD_REQUEST, Reason::NotAdmitted)
}

/// A pseudo-header (`:path`, `:authority`, `:method`) from the raw header list.
fn pseudo<'a>(http: &'a HttpRequest, name: &str) -> Option<&'a [u8]> {
    let map = http.header_map.as_ref()?;
    map.headers.iter().find(|h| h.key == name).map(value_bytes)
}

fn value_bytes(h: &ProtoHeaderValue) -> &[u8] {
    if h.raw_value.is_empty() {
        h.value.as_bytes()
    } else {
        &h.raw_value
    }
}

/// Every non-pseudo header, names lower-cased, duplicates kept apart in arrival order. The raw `header_map` is used
/// when Envoy sent it (`encode_raw_headers`); the comma-joined `headers` map is the fallback.
fn client_headers(http: &HttpRequest) -> Result<HeaderMap, Deny> {
    let mut out = HeaderMap::new();
    let mut add = |name: &str, value: &[u8]| -> Result<(), Deny> {
        if name.starts_with(':') {
            return Ok(());
        }
        let name = HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes())
            .map_err(|_| malformed())?;
        let value = HeaderValue::from_bytes(value).map_err(|_| malformed())?;
        out.append(name, value);
        Ok(())
    };
    match http.header_map.as_ref().filter(|m| !m.headers.is_empty()) {
        Some(map) => {
            for h in &map.headers {
                add(&h.key, value_bytes(h))?;
            }
        }
        None => {
            for (k, v) in &http.headers {
                add(k, v.as_bytes())?;
            }
        }
    }
    Ok(out)
}

fn peer_of(req: &CheckRequest) -> Option<SocketAddr> {
    use super::api::envoy::config::core::v3::address::Address;
    let addr = req.attributes.as_ref()?.source.as_ref()?.address.as_ref()?;
    let Some(Address::SocketAddress(sa)) = addr.address.as_ref() else {
        return None;
    };
    let ip: IpAddr = sa.address.parse().ok()?;
    let port = u16::try_from(sa.port_specifier.as_ref().and_then(|p| match p {
        super::api::envoy::config::core::v3::socket_address::PortSpecifier::PortValue(v) => {
            Some(*v)
        }
        _ => None,
    })?)
    .ok()?;
    Some(SocketAddr::new(ip, port))
}

/// The CONNECT authority, refused the way the Rust CONNECT handler refuses it (400, empty body).
fn connect_target(http: &HttpRequest) -> Result<String, Deny> {
    let raw: Vec<u8> = pseudo(http, ":authority")
        .map(<[u8]>::to_vec)
        .unwrap_or_else(|| http.host.clone().into_bytes());
    let authority = Authority::from_maybe_shared(Bytes::from(raw)).map_err(|_| malformed())?;
    let target = authority.as_str().to_string();
    crate::connect::normalize_authority(&target).ok_or_else(malformed)?;
    Ok(target)
}

/// The path and query exactly as the Rust handlers take them from `Uri`: an absolute-form target yields its path.
fn path_target(http: &HttpRequest) -> Result<String, Deny> {
    let raw: Vec<u8> = pseudo(http, ":path")
        .map(<[u8]>::to_vec)
        .unwrap_or_else(|| http.path.clone().into_bytes());
    let uri = Uri::from_maybe_shared(Bytes::from(raw)).map_err(|_| malformed())?;
    Ok(uri
        .path_and_query()
        .map_or_else(|| uri.path().to_string(), |pq| pq.as_str().to_string()))
}

/// Maps a `CheckRequest` to the transport-neutral request the decision reads. An error is the exact refusal the Rust
/// plane's ingress would have given (400, empty body); no audit line, event or metric accompanies it, as on the Rust
/// plane. The body is never present (a body position is refused later as unsupported).
pub fn to_request_meta(req: &CheckRequest) -> Result<RequestMeta, Deny> {
    let http = req
        .attributes
        .as_ref()
        .and_then(|a| a.request.as_ref())
        .and_then(|r| r.http.as_ref())
        .ok_or_else(malformed)?;
    let method_raw = pseudo(http, ":method").unwrap_or(http.method.as_bytes());
    let method = Method::from_bytes(method_raw).map_err(|_| malformed())?;
    let mut headers = client_headers(http)?;
    // The Rust handlers see `Host` as a header; Envoy folds it into `:authority`.
    let authority = pseudo(http, ":authority").map_or_else(|| http.host.as_bytes(), |a| a);
    if let Ok(host) = HeaderValue::from_bytes(authority) {
        if !authority.is_empty() {
            headers.insert(axum::http::header::HOST, host);
        }
    }
    let (mode, target) = if method == Method::CONNECT {
        (Mode::Connect, connect_target(http)?)
    } else {
        let target = path_target(http)?;
        if is_websocket_handshake(&method, &headers) {
            (Mode::WebSocket, target)
        } else {
            (Mode::Path, target)
        }
    };
    Ok(RequestMeta {
        mode,
        method,
        target,
        headers,
        body: None,
        peer: peer_of(req),
    })
}

fn header_option(name: &str, value: &HeaderValue, action: HeaderAppendAction) -> HeaderValueOption {
    let mut h = ProtoHeaderValue {
        key: name.to_string(),
        ..Default::default()
    };
    match value.to_str() {
        Ok(text) => h.value = text.to_string(),
        Err(_) => h.raw_value = value.as_bytes().to_vec(),
    }
    HeaderValueOption {
        header: Some(h),
        append_action: action as i32,
        ..Default::default()
    }
}

/// A header that overwrites; `None` when the value cannot be a header value (the response must then fail closed,
/// never carry an empty or altered routing header).
fn overwrite(name: &str, value: &str) -> Option<HeaderValueOption> {
    let value = HeaderValue::from_str(value).ok()?;
    Some(header_option(
        name,
        &value,
        HeaderAppendAction::OverwriteIfExistsOrAdd,
    ))
}

fn rpc_status(code: i32, message: &str) -> Option<RpcStatus> {
    Some(RpcStatus {
        code,
        message: message.to_string(),
        details: vec![],
    })
}

/// The slot every Allow carries: who and what, self-describing, so the access log can rebuild audit, metrics and
/// the concurrency caps from it. The id is minted here, never taken from the request.
fn slot_of(allow: &Allow) -> SlotInfo {
    let who = Actor::who(&allow.actor);
    SlotInfo {
        id: SlotInfo::mint_id(),
        entry: allow.entry_id.clone(),
        kind: allow.cap.as_ref().map(|c| c.kind),
        key: allow
            .cap
            .as_ref()
            .map(|c| c.key.clone())
            .unwrap_or_default(),
        route: allow.route,
        principal: who.principal.to_string(),
        workload: who.workload.to_string(),
        turn: (!who.turn.is_empty()).then(|| who.turn.to_string()),
        scope_root: who.scope_root.to_string(),
        audit: SlotAudit {
            dest: allow.audit.dest.clone(),
            kind: allow.audit.kind.clone(),
            authority: if allow.route == Route::PublicConnect {
                allow.authority.clone()
            } else {
                String::new()
            },
            pri: allow.audit.dynamic.as_ref().map(|d| d.pri.clone()),
            owner: allow
                .audit
                .dynamic
                .as_ref()
                .and_then(|d| d.owner)
                .map(|o| o.to_string()),
        },
    }
}

fn slot_metadata(encoded: &str) -> prost_types::Struct {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert(
        SLOT_FIELD.to_string(),
        prost_types::Value {
            kind: Some(prost_types::value::Kind::StringValue(encoded.to_string())),
        },
    );
    prost_types::Struct { fields }
}

/// The headers an Allow sets, in order: routing first, then the decision's own. The first value of a name overwrites
/// whatever the client sent; further values of the same name append.
fn allow_headers(allow: &Allow) -> Option<Vec<HeaderValueOption>> {
    let mut out = Vec::new();
    if allow.scheme != Scheme::Tcp {
        out.push(overwrite(":path", &allow.path_and_query)?);
        out.push(overwrite(":authority", &allow.host_header())?);
    }
    let dial = allow.dial.first().map(ToString::to_string);
    out.push(overwrite(
        "x-envoy-original-dst-host",
        dial.as_deref().unwrap_or(""),
    )?);
    out.push(overwrite(
        "x-kubeclaw-cluster",
        Cluster::of(allow).as_str(),
    )?);
    let mut seen: HashSet<&HeaderName> = HashSet::new();
    for (name, value) in &allow.set_headers {
        let action = if seen.insert(name) {
            HeaderAppendAction::OverwriteIfExistsOrAdd
        } else {
            HeaderAppendAction::AppendIfExistsOrAdd
        };
        out.push(header_option(name.as_str(), value, action));
    }
    Some(out)
}

/// `remove_headers` minus every name this response sets. `host` is the same header as `:authority` in Envoy, so it
/// is not removed when `:authority` is set.
fn removals(allow: &Allow) -> Vec<String> {
    let set: HashSet<&HeaderName> = allow.set_headers.iter().map(|(n, _)| n).collect();
    let authority_set = allow.scheme != Scheme::Tcp;
    allow
        .remove_headers
        .iter()
        .filter(|n| !set.contains(n))
        .filter(|n| !(authority_set && **n == axum::http::header::HOST))
        .map(|n| n.as_str().to_string())
        .collect()
}

/// An Allow becomes the routing and stamping headers, plus the slot in dynamic metadata. A concurrency permit moves
/// into the book here, so it lives until the access log reports the stream closed (or the slot expires).
fn allow_response(mut allow: Box<Allow>, book: &SlotBook) -> Result<CheckResponse, Deny> {
    let Some(headers) = allow_headers(&allow) else {
        // A routing value that cannot be a header value: refuse, never send an empty or altered header.
        return Err(Deny::opaque(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "entry '{}': a routing value is not a valid header value",
                allow.entry_id
            ),
            UPSTREAM_FAILED_BODY,
            Reason::UpstreamError,
        ));
    };
    let info = slot_of(&allow);
    let Some(encoded) = info.try_encode() else {
        // A slot that cannot ride in the metadata could never be refreshed or accounted: refuse (fail closed).
        return Err(if allow.cap.is_some() {
            Deny::empty(StatusCode::SERVICE_UNAVAILABLE, Reason::CapReached)
        } else {
            Deny::opaque(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "entry '{}': the slot does not fit the metadata",
                    allow.entry_id
                ),
                UPSTREAM_FAILED_BODY,
                Reason::UpstreamError,
            )
        });
    };
    let response = CheckResponse {
        status: rpc_status(0, ""),
        dynamic_metadata: Some(slot_metadata(&encoded)),
        http_response: Some(HttpResponse::OkResponse(OkHttpResponse {
            headers,
            headers_to_remove: removals(&allow),
            ..Default::default()
        })),
    };
    book.take(&info, allow.cap.take());
    Ok(response)
}

/// A Deny becomes the refusal the Rust plane sends: status, body and the headers its `into_response` sets.
fn deny_response(deny: Deny) -> (CheckResponse, StatusCode) {
    let status = deny.status;
    let mut headers: Vec<HeaderValueOption> = Vec::new();
    let append = HeaderAppendAction::OverwriteIfExistsOrAdd;
    let body = match &deny.body {
        DenyBody::Empty => String::new(),
        DenyBody::Text(text) => {
            headers.push(header_option(
                "content-type",
                &HeaderValue::from_static("text/plain; charset=utf-8"),
                append,
            ));
            (*text).to_string()
        }
        DenyBody::Coded { code, text } => {
            headers.push(header_option(
                "content-type",
                &HeaderValue::from_static("application/json"),
                append,
            ));
            serde_json::json!({"error": text, "code": code}).to_string()
        }
    };
    for (name, value) in &deny.headers {
        headers.push(header_option(
            name.as_str(),
            value,
            HeaderAppendAction::AppendIfExistsOrAdd,
        ));
    }
    let response = CheckResponse {
        status: rpc_status(GRPC_PERMISSION_DENIED, "denied"),
        dynamic_metadata: None,
        http_response: Some(HttpResponse::DeniedResponse(DeniedHttpResponse {
            status: Some(HttpStatus {
                code: i32::from(status.as_u16()),
            }),
            headers,
            body,
        })),
    };
    (response, status)
}

/// The audit line and egress event of a refusal the adapter itself makes after the decision allowed. The Rust plane
/// writes the equivalent from its handlers; the decision's own denies are already written by `decide`.
fn audit_refusal(allow: &Allow, decision: &str, reason: Reason) {
    let who = Actor::who(&allow.actor);
    match (allow.route, allow.audit.dynamic.as_ref()) {
        (Route::Dynamic, Some(ids)) => crate::dynamic::audit_who(
            who,
            &ids.pri,
            ids.svc,
            ids.owner,
            &allow.audit.dest,
            decision,
            Some(reason),
        ),
        (Route::Dynamic, None) => {}
        _ => crate::proxy::audit_line(
            who,
            &allow.entry_id,
            &allow.audit.dest,
            decision,
            Some(reason),
        ),
    }
}

/// Whether the Rust plane's client would refuse to send this static Allow: its URL did not parse (the decision hands
/// the raw path back in that case) and the handler answers 502 after an `error` audit line.
fn static_url_unsendable(allow: &Allow) -> bool {
    if allow.route != Route::Static {
        return false;
    }
    let scheme = match allow.scheme {
        Scheme::Plain => "http",
        Scheme::Tls | Scheme::Tcp => "https",
    };
    reqwest::Url::parse(&format!(
        "{scheme}://{}{}",
        allow.authority, allow.path_and_query
    ))
    .is_err()
}

/// The refusals the adapter makes on an Allow the decision granted. `None`: send it.
fn refuse_allow(allow: &Allow) -> Option<Deny> {
    if allow.needs_body {
        audit_refusal(allow, "denied", Reason::UnsupportedPosition);
        return Some(Deny::text(
            StatusCode::FORBIDDEN,
            UNSUPPORTED_POSITION_BODY,
            Reason::UnsupportedPosition,
        ));
    }
    if allow.dial.is_empty() {
        return Some(Deny::opaque(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "entry '{}': allow carries no address to dial",
                allow.entry_id
            ),
            UPSTREAM_FAILED_BODY,
            Reason::UpstreamError,
        ));
    }
    if static_url_unsendable(allow) {
        audit_refusal(allow, "error", Reason::UpstreamError);
        return Some(Deny::opaque(
            StatusCode::BAD_GATEWAY,
            format!(
                "upstream request to entry '{}' failed: url is not valid",
                allow.entry_id
            ),
            UPSTREAM_FAILED_BODY,
            Reason::UpstreamError,
        ));
    }
    None
}

/// Whether a CONNECT's authority is one hyper delivers to the handler (it parses as an authority), so that the Rust
/// plane's CONNECT handler is the one that answered its 400 (and counted it). `false` for a non-CONNECT and for an
/// authority hyper itself refuses.
fn connect_refused_by_handler(req: &CheckRequest) -> bool {
    let Some(http) = req
        .attributes
        .as_ref()
        .and_then(|a| a.request.as_ref())
        .and_then(|r| r.http.as_ref())
    else {
        return false;
    };
    if pseudo(http, ":method").unwrap_or(http.method.as_bytes()) != b"CONNECT" {
        return false;
    }
    let raw: Vec<u8> = pseudo(http, ":authority")
        .map(<[u8]>::to_vec)
        .unwrap_or_else(|| http.host.clone().into_bytes());
    Authority::from_maybe_shared(Bytes::from(raw)).is_ok()
}

/// The body of the refusal of a WebSocket handshake that carries a body (the Rust handler's text).
const WS_BODY_REFUSAL: &str = "websocket handshake must not carry a body";

/// Whether this is a WebSocket handshake with a body: `content-length` above 0 or any `transfer-encoding`. The Rust
/// handler (`websocket::handle`) refuses it with 400 before it decides anything, whatever the size (M3, C10). Envoy's
/// codec removes `transfer-encoding: chunked` from the headers ext_authz sees, and ext_authz does not buffer the body
/// of an upgrade request, so a chunked handshake cannot be refused here (`websocket_handshake_chunked_body_is_refused`).
fn websocket_handshake_has_body(meta: &RequestMeta) -> bool {
    use axum::http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
    meta.mode == Mode::WebSocket
        && (meta
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|n| n > 0)
            || meta.headers.contains_key(TRANSFER_ENCODING))
}

/// The response and, for a refusal, its status (for the request counter).
fn respond(verdict: Verdict, book: &SlotBook) -> (CheckResponse, Option<StatusCode>) {
    match verdict {
        Verdict::Deny(deny) => {
            let (r, status) = deny_response(deny);
            (r, Some(status))
        }
        Verdict::Allow(allow) => match refuse_allow(&allow) {
            // `allow` drops here, returning any permit it took.
            Some(deny) => {
                let (r, status) = deny_response(deny);
                (r, Some(status))
            }
            None => match allow_response(allow, book) {
                Ok(response) => (response, None),
                Err(deny) => {
                    let (r, status) = deny_response(deny);
                    (r, Some(status))
                }
            },
        },
    }
}

/// `Verdict` -> `CheckResponse`. An Allow's permit moves into `book`; a Deny (or an Allow the adapter refuses) drops it.
pub fn to_check_response(v: Verdict, book: &SlotBook) -> CheckResponse {
    respond(v, book).0
}

/// The ext_authz gRPC service.
pub struct AuthzService {
    state: Arc<AppState>,
    book: Arc<SlotBook>,
}

impl AuthzService {
    pub fn new(state: Arc<AppState>, book: Arc<SlotBook>) -> Self {
        AuthzService { state, book }
    }

    async fn answer(&self, req: &CheckRequest) -> CheckResponse {
        let meta = match to_request_meta(req) {
            Ok(m) => m,
            Err(deny) => {
                // The Rust plane counts the CONNECT handler's own 400 (`connect::handle` records every response it
                // gives) and counts nothing for a request line hyper refuses before any handler (C8).
                if connect_refused_by_handler(req) {
                    crate::metrics::record_request(
                        crate::metrics::ENTRY_NONE,
                        Outcome::classify(deny.status, false),
                    );
                }
                return deny_response(deny).0;
            }
        };
        let ctx = DecisionCtx::new(&self.state);
        let verdict = if websocket_handshake_has_body(&meta) {
            Verdict::Deny(Deny::text(
                StatusCode::BAD_REQUEST,
                WS_BODY_REFUSAL,
                Reason::NotAdmitted,
            ))
        } else {
            decide(&ctx, meta.clone()).await
        };
        let label = metrics_entry(&ctx, &meta, &verdict);
        let (response, refused) = respond(verdict, &self.book);
        if let Some(status) = refused {
            crate::metrics::record_request(&label, Outcome::classify(status, false));
        }
        response
    }
}

#[tonic::async_trait]
impl Authorization for AuthzService {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        Ok(Response::new(self.answer(request.get_ref()).await))
    }
}

#[cfg(test)]
#[path = "authz_tests.rs"]
mod tests;

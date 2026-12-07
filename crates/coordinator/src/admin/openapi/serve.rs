//! `GET /v1/openapi.json`: the static API description.

use axum::http::HeaderMap;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

use super::{doc, document, RouteDoc};
use crate::admin::access::{Access, AdminRoutes};
use crate::admin::strict::{NoParams, StrictQuery};

/// Any valid credential, a tool-scoped key too: the document is the static shape of the API, the same for everyone, and reveals nothing
/// of the deployment (no registry contents, no names). The confinement list of `access::tool_key_may_reach` names it on purpose.
const OPEN: Access = Access::Authenticated {
    handler_enforced: None,
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/openapi.json", openapi_route, OPEN)
}

pub(crate) fn api() -> Vec<RouteDoc> {
    vec![doc("GET", "/v1/openapi.json", "The OpenAPI 3.1 description of this API.", "meta")
        .header("If-None-Match", super::schema::string(), "The `ETag` of a copy the client holds.")
        .ok(200, serde_json::json!({
            "type": "object",
            "required": ["openapi", "info", "paths", "components"],
            "description": "The OpenAPI 3.1 document of this server version (the same text as `docs/openapi.json` of its release); only its top-level keys are declared here."
        }))
        .no_content(304)]
}

/// The document serialized once per process, with its `ETag`: it changes only with the binary.
fn cached() -> &'static (bytes::Bytes, String) {
    static CACHE: std::sync::OnceLock<(bytes::Bytes, String)> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let bytes = serde_json::to_vec(document()).expect("the document serializes");
        let digest = Sha256::digest(&bytes);
        let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        (bytes::Bytes::from(bytes), format!("\"{hex}\""))
    })
}

/// `If-None-Match` per RFC 9110: `*`, or a comma-separated list of entity tags compared weakly (a `W/` prefix is ignored).
fn matches_tag(header: &str, tag: &str) -> bool {
    header
        .split(',')
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == tag)
}

async fn openapi_route(headers: HeaderMap, StrictQuery(_): StrictQuery<NoParams>) -> Response {
    let (bytes, tag) = cached();
    let fresh = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| matches_tag(v, tag));
    let mut resp = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut r = bytes.clone().into_response();
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        r
    };
    let h = resp.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_str(tag).expect("hex"));
    // The document changes with the binary and the response is for an authenticated caller: `private`; `no-cache` makes a client
    // revalidate with the ETag every time, so it sees a new document right after an upgrade.
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    resp
}

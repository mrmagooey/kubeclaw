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
        .ok(200, serde_json::json!({ "type": "object", "required": ["openapi", "info", "paths", "components"] }))
        .no_content(304)]
}

fn etag() -> &'static str {
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| {
        let digest = Sha256::digest(document().to_string().as_bytes());
        let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        format!("\"{hex}\"")
    })
}

async fn openapi_route(headers: HeaderMap, StrictQuery(_): StrictQuery<NoParams>) -> Response {
    let tag = etag();
    let mut resp = if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(tag)
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        axum::Json(document()).into_response()
    };
    let h = resp.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_str(tag).expect("hex"));
    // The document changes only with the binary; the response is for an authenticated caller, so it is `private`.
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    resp
}

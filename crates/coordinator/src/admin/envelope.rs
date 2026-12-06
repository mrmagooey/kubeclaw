//! The router-level guarantee of convention 4: every non-2xx answer of the admin listener is the JSON error envelope, whichever layer
//! produced it. [`seal`] wraps the whole listener (the timeout-bounded routes, the streams and `/healthz`):
//!
//! - a response of status 400 or more that [`AdminError`] did not build (axum's bodiless `404`/`405`, a plain-text extractor rejection,
//!   a `413` from the body limit, a layer's `408`, a route's own ad-hoc JSON) is replaced by the envelope for its status (the status
//!   is kept; `Allow` and `Retry-After` are kept) and logged at warn with the method and matched route;
//! - a panic in a handler is `500 internal_error`, logged with the method and route, the payload never sent;
//! - the one exception is the bodiless `401` of a failed `POST /authenticate` (it must not distinguish causes).
//!
//! Handlers still answer their own specific codes; this is the net below them, so a route added later cannot escape it.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures::FutureExt;

use super::error::AdminError;

/// The path of the login route: its bodiless `401` is the one answer left as it is.
const LOGIN_PATH: &str = "/authenticate";

/// The whole-request timeout of the bounded routes: `408 request_timeout` as JSON.
pub(crate) async fn timeout_layer(
    State(timeout): State<Duration>,
    req: Request,
    next: Next,
) -> Response {
    match tokio::time::timeout(timeout, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => AdminError::new(
            StatusCode::REQUEST_TIMEOUT,
            "request_timeout",
            "the request did not complete in time",
        )
        .into_response(),
    }
}

/// Marks a response built by [`AdminError`] (or by the probe that adds keys to the envelope): the router net trusts a `>= 400`
/// answer only when it carries this, so a route that builds its own error body cannot escape the envelope.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Enveloped;

/// The code and message of a status no handler gave an envelope for. The status is kept: a `403` stays a `403`.
fn generic(status: StatusCode) -> (&'static str, &'static str) {
    match status.as_u16() {
        400 => ("invalid_request", "the request is malformed"),
        401 => ("unauthorized", "missing or invalid bearer token"),
        403 => ("forbidden", "this operation is not permitted"),
        404 => ("not_found", "no such route"),
        405 => ("method_not_allowed", "this route does not take that method"),
        408 => ("request_timeout", "the request did not complete in time"),
        409 => (
            "unexpected_conflict",
            "the request conflicts with the current state",
        ),
        413 => (
            "body_too_large",
            "the request body is larger than this route accepts",
        ),
        415 => (
            "unsupported_media_type",
            "the request body has a media type this route does not read",
        ),
        422 => (
            "invalid_body",
            "the request body does not match the expected shape",
        ),
        429 => ("rate_limited", "too many requests; retry later"),
        502 => ("bad_gateway", "an upstream service answered badly"),
        503 => (
            "service_unavailable",
            "the service is temporarily unavailable",
        ),
        504 => (
            "gateway_timeout",
            "an upstream service did not answer in time",
        ),
        other if (400..500).contains(&other) => ("invalid_request", "the request cannot be served"),
        _ => ("internal_error", "internal error"),
    }
}

/// The `Retry-After` of a foreign 429 or 503 that carried none.
const FOREIGN_RETRY_AFTER_SECS: u32 = 5;

/// The envelope for a bodiless, plain-text or foreign error response, carrying over the headers that mean something. A status the
/// registry has no code for (a net-level `4xx`/`5xx` no route produces) keeps its status with `invalid_request` / `internal_error`.
fn envelope_for(resp: &Response) -> Response {
    let status = resp.status();
    let (code, message) = generic(status);
    let mut out = if super::codes::agrees(status.as_u16(), code) {
        AdminError::new(status, code, message).into_response()
    } else {
        let body = serde_json::json!({"code": code, "message": message});
        let mut out = (status, axum::Json(body)).into_response();
        out.extensions_mut().insert(Enveloped);
        out
    };
    for name in [header::ALLOW, header::RETRY_AFTER] {
        if let Some(v) = resp.headers().get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    if matches!(status.as_u16(), 429 | 503) {
        out.headers_mut()
            .entry(header::RETRY_AFTER)
            .or_insert(axum::http::HeaderValue::from(FOREIGN_RETRY_AFTER_SECS));
    }
    out
}

/// See the module comment.
pub(crate) async fn seal(req: Request, next: Next) -> Response {
    let login = req.method() == Method::POST && req.uri().path() == LOGIN_PATH;
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| req.uri().path().to_string(), |m| m.as_str().to_string());
    // The runs API's answers are never cached, also the ones an extractor refused before the handler's own `finish`.
    let no_store = ["/v1/agent-runs", "/v1/tool-calls"]
        .iter()
        .any(|p| req.uri().path().starts_with(p));
    let resp = match AssertUnwindSafe(next.run(req)).catch_unwind().await {
        Ok(resp) => resp,
        Err(_) => {
            // The payload stays in the process: it may name a value of the request.
            tracing::error!(%method, %route, "an admin handler panicked");
            return AdminError::internal().into_response();
        }
    };
    let status = resp.status();
    let keep = status.as_u16() < 400
        || resp.extensions().get::<Enveloped>().is_some()
        || (login && status == StatusCode::UNAUTHORIZED);
    let mut out = if keep {
        resp
    } else {
        tracing::warn!(%method, %route, %status, "a route answered an error outside the envelope; replaced");
        envelope_for(&resp)
    };
    if no_store {
        out.headers_mut()
            .entry(header::CACHE_CONTROL)
            .or_insert(axum::http::HeaderValue::from_static("no-store"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::{get, post};
    use axum::Router;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route(
                "/plain400",
                get(|| async { (StatusCode::BAD_REQUEST, "plain text") }),
            )
            .route(
                "/boom",
                get(|| async {
                    if std::hint::black_box(true) {
                        panic!("boom");
                    }
                    "unreachable"
                }),
            )
            .route("/s403", get(|| async { StatusCode::FORBIDDEN }))
            .route("/s409", get(|| async { (StatusCode::CONFLICT, "x") }))
            .route(
                "/s429",
                get(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "17")],
                        "slow",
                    )
                }),
            )
            .route("/s502", get(|| async { StatusCode::BAD_GATEWAY }))
            .route("/s503", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .route("/s410", get(|| async { StatusCode::GONE }))
            .route(
                "/foreign_json",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"error": "legacy", "echo": "marker"})),
                    )
                }),
            )
            .route(
                "/enveloped",
                get(|| async { AdminError::bad_request("invalid_limit", "m") }),
            )
            .route("/authenticate", post(|| async { StatusCode::UNAUTHORIZED }))
            .route("/other401", post(|| async { StatusCode::UNAUTHORIZED }))
            .layer(axum::middleware::from_fn(seal))
    }

    async fn call(method: &str, path: &str) -> (StatusCode, Option<String>, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let resp = app().oneshot(req).await.unwrap();
        let status = resp.status();
        let allow = resp
            .headers()
            .get("allow")
            .map(|v| v.to_str().unwrap().to_string());
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap()
            .to_vec();
        (status, allow, body)
    }

    fn code(body: &[u8]) -> String {
        serde_json::from_slice::<serde_json::Value>(body).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn success_is_untouched() {
        let (s, _, b) = call("GET", "/ok").await;
        assert_eq!((s, b.as_slice()), (StatusCode::OK, b"ok".as_slice()));
    }

    #[tokio::test]
    async fn unmatched_path_and_wrong_method_are_enveloped() {
        let (s, _, b) = call("GET", "/nope").await;
        assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "not_found".into()));
        let (s, allow, b) = call("POST", "/ok").await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed".into())
        );
        assert!(allow.unwrap().contains("GET"));
    }

    #[tokio::test]
    async fn a_plain_text_error_and_a_panic_are_enveloped() {
        let (s, _, b) = call("GET", "/plain400").await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::BAD_REQUEST, "invalid_request".into())
        );
        let (s, _, b) = call("GET", "/boom").await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error".into())
        );
    }

    async fn full(path: &str) -> (StatusCode, Option<String>, serde_json::Value) {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let resp = app().oneshot(req).await.unwrap();
        let status = resp.status();
        let retry = resp
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, retry, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn a_foreign_error_keeps_its_status_and_gets_a_registered_code() {
        for (path, status, code) in [
            ("/s403", 403, "forbidden"),
            ("/s409", 409, "unexpected_conflict"),
            ("/s429", 429, "rate_limited"),
            ("/s502", 502, "bad_gateway"),
            ("/s503", 503, "service_unavailable"),
            ("/foreign_json", 400, "invalid_request"),
        ] {
            let (s, _, v) = full(path).await;
            assert_eq!(
                (s.as_u16(), v["code"].as_str()),
                (status, Some(code)),
                "{path}"
            );
            assert!(!v.to_string().contains("marker"), "{path}: {v}");
            assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()));
        }
        let (s, _, v) = full("/s410").await;
        assert_eq!(
            (s.as_u16(), v["code"].as_str()),
            (410, Some("invalid_request"))
        );
    }

    #[tokio::test]
    async fn a_foreign_429_keeps_its_retry_after_and_a_503_gets_one() {
        assert_eq!(full("/s429").await.1.as_deref(), Some("17"));
        assert_eq!(full("/s503").await.1.as_deref(), Some("5"));
        assert_eq!(full("/s502").await.1, None);
    }

    #[tokio::test]
    async fn an_admin_error_passes_through_untouched() {
        let (s, _, v) = full("/enveloped").await;
        assert_eq!(
            (s.as_u16(), v["code"].as_str()),
            (400, Some("invalid_limit"))
        );
    }

    #[tokio::test]
    async fn only_the_login_401_stays_bodiless() {
        let (s, _, b) = call("POST", "/authenticate").await;
        assert_eq!((s, b.len()), (StatusCode::UNAUTHORIZED, 0));
        let (s, _, b) = call("POST", "/other401").await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::UNAUTHORIZED, "unauthorized".into())
        );
    }
}

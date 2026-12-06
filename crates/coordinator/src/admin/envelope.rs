//! The router-level guarantee of convention 4: every non-2xx answer of the admin listener is the JSON error envelope, whichever layer
//! produced it. [`seal`] wraps the whole listener (the timeout-bounded routes, the streams and `/healthz`):
//!
//! - a response of status 400 or more whose content type is not JSON (axum's bodiless `404`/`405`, a plain-text extractor rejection, a
//!   `413` from the body limit, a layer's `408`) is replaced by the envelope for its status, keeping `Allow` and `Retry-After`;
//! - a panic in a handler is `500 internal_error`;
//! - the one exception is the bodiless `401` of a failed `POST /authenticate` (it must not distinguish causes).
//!
//! Handlers still answer their own specific codes; this is the net below them, so a route added later cannot escape it.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use axum::extract::{Request, State};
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

fn is_json(resp: &Response) -> bool {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"))
}

/// The code and message of a status no handler gave a body for.
fn generic(status: StatusCode) -> (StatusCode, &'static str, &'static str) {
    let (code, message) = match status.as_u16() {
        400 => ("invalid_request", "the request is malformed"),
        401 => ("unauthorized", "missing or invalid bearer token"),
        404 => ("not_found", "no such route"),
        405 => ("method_not_allowed", "this route does not take that method"),
        408 => ("request_timeout", "the request did not complete in time"),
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
        _ => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal error",
            )
        }
    };
    (status, code, message)
}

/// The envelope for a bodiless or plain-text error response, carrying over the headers that mean something.
fn envelope_for(resp: Response) -> Response {
    let (status, code, message) = generic(resp.status());
    let mut out = AdminError::new(status, code, message).into_response();
    for name in [header::ALLOW, header::RETRY_AFTER] {
        if let Some(v) = resp.headers().get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

/// See the module comment.
pub(crate) async fn seal(req: Request, next: Next) -> Response {
    let login = req.method() == Method::POST && req.uri().path() == LOGIN_PATH;
    // The runs API's answers are never cached, also the ones an extractor refused before the handler's own `finish`.
    let no_store = ["/v1/agent-runs", "/v1/tool-calls"]
        .iter()
        .any(|p| req.uri().path().starts_with(p));
    let resp = match AssertUnwindSafe(next.run(req)).catch_unwind().await {
        Ok(resp) => resp,
        Err(_) => {
            tracing::error!("an admin handler panicked");
            return AdminError::internal().into_response();
        }
    };
    let status = resp.status();
    let keep =
        status.as_u16() < 400 || is_json(&resp) || (login && status == StatusCode::UNAUTHORIZED);
    let mut out = if keep { resp } else { envelope_for(resp) };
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

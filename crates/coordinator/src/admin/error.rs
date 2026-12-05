//! The one JSON error body of the admin REST surface (forgejo #22):
//! `{"code": "<snake_case>", "message": "...", "field"?: "...",
//! "required_permission"?: "admin:<x>", "required_verb"?: "read"|"admin"}`. Every admin handler returns an
//! [`AdminError`] -- except `POST /authenticate`, whose failure is a
//! deliberate bare 401 (no body at all, so "unknown user" and "wrong
//! password" cannot be told apart).
//!
//! `message` is for humans (the `kubeclaw-admin` CLI prints it verbatim);
//! `code` is for programs. Neither ever carries a secret, a password or a
//! fragment of the request body.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::Verb;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    /// The request field the error is about, when there is one.
    pub field: Option<String>,
    /// On a 403: the `admin:<x>` grant the caller lacks.
    pub required_permission: Option<String>,
    /// On a 403: the verb needed on it, `"read"` or `"admin"`.
    pub required_verb: Option<String>,
    /// On a `409 not_pending`: the approval's state (docs/specs/2026-11-20-v2-structured-approvals.md section 4.5).
    pub state: Option<String>,
    /// Seconds for the `Retry-After` header of a 429 or a retryable 503.
    pub retry_after_secs: Option<u32>,
}

#[derive(Serialize)]
struct Body<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_permission: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_verb: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<u64>,
}

impl AdminError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            field: None,
            required_permission: None,
            required_verb: None,
            state: None,
            retry_after_secs: None,
        }
    }

    /// Adds the `Retry-After` header (seconds).
    pub fn with_retry_after(mut self, secs: u32) -> Self {
        self.retry_after_secs = Some(secs);
        self
    }

    /// Adds the approval `state` the error reports.
    pub fn with_state(mut self, state: impl Into<String>) -> Self {
        self.state = Some(state.into());
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 401: missing, unknown, expired or revoked credentials. One message
    /// for every cause, so it distinguishes nothing.
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        )
    }

    /// 401 for a channel adapter's credential (missing headers, unknown instance or wrong credential alike).
    pub fn unauthorized_channel() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid channel credential",
        )
    }

    /// 403 for a missing grant; names the grant (the caller already knows
    /// the endpoint and the grant strings are static, so this leaks nothing).
    pub fn forbidden(required_permission: impl Into<String>, verb: Verb) -> Self {
        let perm = required_permission.into();
        let verb = match verb {
            Verb::Read => "read",
            Verb::Admin => "admin",
            Verb::Invoke => "invoke",
        };
        let mut e = Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("this operation requires the `{verb} {perm}` permission"),
        );
        e.required_permission = Some(perm);
        e.required_verb = Some(verb.to_string());
        e
    }

    /// 403 that is not a plain missing grant (escalation guard etc.).
    pub fn forbidden_because(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        )
    }

    /// A status and a (possibly empty) human message, with the generic code
    /// for that status. The bridge for handlers that still build
    /// `(StatusCode, String)`.
    pub fn from_status_message(status: StatusCode, message: impl Into<String>) -> Self {
        let message = message.into();
        let (code, generic) = generic_for(status);
        let message = if message.is_empty() {
            generic.to_string()
        } else {
            message
        };
        Self::new(status, code, message)
    }
}

fn generic_for(status: StatusCode) -> (&'static str, &'static str) {
    match status {
        StatusCode::BAD_REQUEST => ("bad_request", "the request is invalid"),
        StatusCode::UNAUTHORIZED => ("unauthorized", "missing or invalid bearer token"),
        StatusCode::FORBIDDEN => ("forbidden", "permission denied"),
        StatusCode::NOT_FOUND => ("not_found", "not found"),
        StatusCode::CONFLICT => ("conflict", "the request conflicts with current state"),
        StatusCode::UNPROCESSABLE_ENTITY => ("unprocessable", "the request cannot be processed"),
        StatusCode::SERVICE_UNAVAILABLE => ("unavailable", "service unavailable"),
        StatusCode::BAD_GATEWAY => ("bad_gateway", "upstream failure"),
        StatusCode::GATEWAY_TIMEOUT => ("timeout", "upstream timeout"),
        s if s.is_server_error() => ("internal_error", "internal error"),
        _ => ("error", "request failed"),
    }
}

impl From<StatusCode> for AdminError {
    fn from(status: StatusCode) -> Self {
        Self::from_status_message(status, String::new())
    }
}

impl From<(StatusCode, String)> for AdminError {
    fn from((status, message): (StatusCode, String)) -> Self {
        Self::from_status_message(status, message)
    }
}

impl From<(StatusCode, &str)> for AdminError {
    fn from((status, message): (StatusCode, &str)) -> Self {
        Self::from_status_message(status, message)
    }
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl AdminError {
    /// The response with a `current` count added to the body (`409 orphans_changed`). A count is not a member of the error itself: the
    /// error is returned by value in every handler, and its size is ratcheted.
    pub fn into_response_with_current(self, current: u64) -> Response {
        self.respond(Some(current))
    }

    fn respond(self, current: Option<u64>) -> Response {
        let body = Body {
            code: &self.code,
            message: &self.message,
            field: self.field.as_deref(),
            required_permission: self.required_permission.as_deref(),
            required_verb: self.required_verb.as_deref(),
            state: self.state.as_deref(),
            current,
        };
        let retry_after = self.retry_after_secs;
        let mut resp = (self.status, Json(body)).into_response();
        if let Some(secs) = retry_after {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(secs),
            );
        }
        resp
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        self.respond(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body_of(e: AdminError) -> (StatusCode, serde_json::Value) {
        let resp = e.into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn serialises_exactly_code_and_message_when_nothing_else_is_set() {
        let (status, v) = body_of(AdminError::not_found("no such user `bob`")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            v,
            serde_json::json!({"code": "not_found", "message": "no such user `bob`"})
        );
    }

    #[tokio::test]
    async fn forbidden_names_the_required_permission() {
        let (status, v) = body_of(AdminError::forbidden("admin:roles", Verb::Read)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(v["code"], "forbidden");
        assert_eq!(v["required_permission"], "admin:roles");
        assert_eq!(v["required_verb"], "read");
        assert!(v["message"].as_str().unwrap().contains("read admin:roles"));
        assert!(v.get("field").is_none());
    }

    #[tokio::test]
    async fn retry_after_is_a_header_and_never_a_body_key() {
        let resp = AdminError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_streams", "m")
            .with_retry_after(5)
            .into_response();
        assert_eq!(resp.headers().get("retry-after").unwrap(), "5");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            v.get("retry_after_secs").is_none() && v.get("retry_after").is_none(),
            "{v}"
        );
        let plain = AdminError::not_found("x").into_response();
        assert!(plain.headers().get("retry-after").is_none());
    }

    #[tokio::test]
    async fn with_field_adds_the_field_key() {
        let (status, v) =
            body_of(AdminError::bad_request("invalid_verb", "bad verb").with_field("verb")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            v,
            serde_json::json!({"code": "invalid_verb", "message": "bad verb", "field": "verb"})
        );
    }

    #[tokio::test]
    async fn bare_status_conversion_gets_a_generic_code_and_message() {
        let (status, v) = body_of(StatusCode::INTERNAL_SERVER_ERROR.into()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["code"], "internal_error");
        assert!(!v["message"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn status_message_pair_keeps_the_message() {
        let (_, v) =
            body_of((StatusCode::CONFLICT, "binding already exists".to_string()).into()).await;
        assert_eq!(v["code"], "conflict");
        assert_eq!(v["message"], "binding already exists");
    }
}

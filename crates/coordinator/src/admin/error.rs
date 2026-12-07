//! The one JSON error body of the admin REST surface (forgejo #22):
//! `{"code": "<snake_case>", "message": "...", "field"?: "...",
//! "required_permission"?: "admin:<x>", "required_verb"?: "read"|"admin"}`. Every admin handler returns an
//! [`AdminError`] -- except `POST /v1/session`, whose failure is a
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
    /// Test builds only: the parameters a route's strict query accepts, sent as `x-kubeclaw-expected-parameters` on an
    /// `unknown_parameter` answer so a test can compare them with the declarations (`tests/openapi.rs`). Never in a shipped binary.
    #[cfg(any(test, feature = "test-hooks"))]
    pub expected_parameters: Option<Vec<String>>,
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
    /// The approval's `status` on a `409 not_pending` (the key is `status`: convention 8; the field keeps its old name here).
    #[serde(rename = "status", skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<u64>,
    /// The turn a `409 foreground_run` points at.
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<&'a str>,
}

impl AdminError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        debug_assert!(
            super::codes::agrees(status.as_u16(), &code),
            "error code `{code}` with status {status} is not in admin/codes.rs"
        );
        Self {
            status,
            code,
            message: message.into(),
            field: None,
            required_permission: None,
            required_verb: None,
            state: None,
            retry_after_secs: None,
            #[cfg(any(test, feature = "test-hooks"))]
            expected_parameters: None,
        }
    }

    /// Test builds only: records the accepted parameters on the error (see the field).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_expected_parameters(mut self, names: Vec<String>) -> Self {
        self.expected_parameters = Some(names);
        self
    }

    /// Adds the `Retry-After` header (seconds).
    pub fn with_retry_after(mut self, secs: u32) -> Self {
        self.retry_after_secs = Some(secs);
        self
    }

    /// Adds the approval `status` the error reports.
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
        self.respond(Some(current), None)
    }

    /// The response with the `turn_id` the error is about added to the body (`409 foreground_run`); same reason as `current`.
    pub fn into_response_with_turn(self, turn_id: &str) -> Response {
        self.respond(None, Some(turn_id))
    }

    fn respond(self, current: Option<u64>, turn_id: Option<&str>) -> Response {
        // Registry enforcement in every build: a code that is unregistered or carries another status never reaches a client.
        if !super::codes::agrees(self.status.as_u16(), &self.code) {
            tracing::error!(
                code = %self.code,
                status = %self.status,
                "an admin error disagrees with admin/codes.rs; answering 500 internal_error"
            );
            return Self::internal().respond(None, None);
        }
        let body = Body {
            code: &self.code,
            message: &self.message,
            field: self.field.as_deref(),
            required_permission: self.required_permission.as_deref(),
            required_verb: self.required_verb.as_deref(),
            state: self.state.as_deref(),
            current,
            turn_id,
        };
        let retry_after = self.retry_after_secs.or_else(|| {
            let d = super::codes::default_retry_after(&self.code);
            (d > 0).then_some(d)
        });
        let mut resp = (self.status, Json(body)).into_response();
        resp.extensions_mut().insert(super::envelope::Enveloped);
        if let Some(secs) = retry_after {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(secs),
            );
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(names) = &self.expected_parameters {
            if let Ok(v) = axum::http::HeaderValue::from_str(&names.join(",")) {
                resp.headers_mut()
                    .insert("x-kubeclaw-expected-parameters", v);
            }
        }
        resp
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        self.respond(None, None)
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
}

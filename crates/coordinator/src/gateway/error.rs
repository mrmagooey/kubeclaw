//! Gateway refusals (spec §4.12): every one is an Anthropic-shape body with a
//! FIXED message (no internal detail, no claim values); the message starts with
//! the reason code, which is also what an audit row records.
use axum::http::{header::RETRY_AFTER, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NoToken,
    ConflictingCredentials,
    BadToken,
    TurnEnded,
    TokenRevoked,
    DepthExceeded,
    PrincipalDisabled,
    ViaUnknown,
    NotDeclared,
    NotPermitted,
    HookNotCallable,
    WrongKind,
    AnonymousDenied,
    TargetUnknown,
    BudgetExceeded,
    QuotaExceeded {
        retry_after_secs: u64,
    },
    ConcurrencyCap,
    BodyTooLarge,
    /// The client stalled mid-body (slowloris guard on the pre-auth permit).
    BodyReadTimeout,
    InvalidRequest(&'static str),
    ModelNotAllowed,
    UpstreamTransport,
    /// The overall `/mcp` request deadline elapsed.
    GatewayTimeout,
    Internal,
    NotFound,
    MethodNotAllowed,
    /// An optional gateway operation (embeddings) that the operator has not configured.
    OperationNotConfigured,
}

impl Reason {
    fn parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::NoToken => (
                S::UNAUTHORIZED,
                "authentication_error",
                "no_token: a delegation token is required (x-api-key or x-kubeclaw-delegation)",
            ),
            Reason::BadToken => (
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_token: the delegation token was not accepted",
            ),
            Reason::TurnEnded => (
                S::UNAUTHORIZED,
                "authentication_error",
                "turn_ended: the turn this token was issued for has ended",
            ),
            Reason::TokenRevoked => (
                S::UNAUTHORIZED,
                "authentication_error",
                "token_revoked: this service token has been revoked",
            ),
            Reason::ConflictingCredentials => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "conflicting_credentials: x-api-key and x-kubeclaw-delegation differ",
            ),
            Reason::InvalidRequest(m) => (S::BAD_REQUEST, "invalid_request_error", m),
            Reason::ModelNotAllowed => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "model_not_allowed: this model is not allowed by the gateway",
            ),
            Reason::DepthExceeded => (
                S::FORBIDDEN,
                "permission_error",
                "depth_exceeded: the nested call depth limit was reached",
            ),
            Reason::PrincipalDisabled => (
                S::FORBIDDEN,
                "permission_error",
                "principal_disabled: the principal behind this token is disabled",
            ),
            Reason::ViaUnknown => (
                S::FORBIDDEN,
                "permission_error",
                "via_unknown: the calling workload is not registered",
            ),
            Reason::NotDeclared => (
                S::FORBIDDEN,
                "permission_error",
                "not_declared: the calling workload's manifest does not declare this target",
            ),
            Reason::NotPermitted => (
                S::FORBIDDEN,
                "permission_error",
                "not_permitted: the principal may not use this target",
            ),
            Reason::HookNotCallable => (
                S::FORBIDDEN,
                "permission_error",
                "hook_not_callable: reserved hook names cannot be called",
            ),
            Reason::WrongKind => (
                S::FORBIDDEN,
                "permission_error",
                "wrong_kind: the token's principal kind does not match its mode",
            ),
            Reason::AnonymousDenied => (
                S::FORBIDDEN,
                "permission_error",
                "anonymous_denied: this identity has no access",
            ),
            Reason::TargetUnknown => (
                S::FORBIDDEN,
                "permission_error",
                "target_unknown: the target capability is not registered",
            ),
            Reason::NotFound => (S::NOT_FOUND, "not_found_error", "not_found: unknown path"),
            Reason::OperationNotConfigured => (
                S::NOT_FOUND,
                "not_found_error",
                "operation_not_configured: this operation is not configured on the gateway",
            ),
            Reason::MethodNotAllowed => (
                S::METHOD_NOT_ALLOWED,
                "not_found_error",
                "method_not_allowed: unsupported method",
            ),
            Reason::BodyTooLarge => (
                S::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request_too_large: the request body exceeds the gateway limit",
            ),
            Reason::BodyReadTimeout => (
                S::REQUEST_TIMEOUT,
                "request_timeout",
                "request_timeout: the request body was not received in time",
            ),
            Reason::BudgetExceeded => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "nested_budget_exceeded: this turn's nested call budget is used up",
            ),
            Reason::QuotaExceeded { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "quota_exceeded: quota exhausted; see retry-after",
            ),
            Reason::ConcurrencyCap => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "concurrency_cap: too many requests in flight",
            ),
            Reason::UpstreamTransport => (
                S::BAD_GATEWAY,
                "api_error",
                "upstream_unavailable: the upstream could not be reached",
            ),
            Reason::GatewayTimeout => (
                S::GATEWAY_TIMEOUT,
                "timeout_error",
                "gateway_timeout: the request did not complete in time",
            ),
            Reason::Internal => (
                S::INTERNAL_SERVER_ERROR,
                "api_error",
                "internal_error: the gateway failed closed",
            ),
        }
    }
    pub fn status(self) -> StatusCode {
        self.parts().0
    }
    pub fn error_type(self) -> &'static str {
        self.parts().1
    }
    /// The message prefix before the first ':' -- what an audit row records.
    pub fn code(self) -> &'static str {
        self.parts().2.split(':').next().unwrap_or("")
    }
}

impl IntoResponse for Reason {
    fn into_response(self) -> Response {
        let (status, ty, message) = self.parts();
        let mut resp = (
            status,
            Json(serde_json::json!({
                "type": "error",
                "error": { "type": ty, "message": message }
            })),
        )
            .into_response();
        if let Reason::QuotaExceeded { retry_after_secs } = self {
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(retry_after_secs));
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §4.12, verbatim: (status, error.type) per reason.
    #[test]
    fn every_reason_maps_to_its_spec_status_and_error_type() {
        use StatusCode as S;
        let cases: &[(Reason, S, &str)] = &[
            (Reason::NoToken, S::UNAUTHORIZED, "authentication_error"),
            (Reason::BadToken, S::UNAUTHORIZED, "authentication_error"),
            (Reason::TurnEnded, S::UNAUTHORIZED, "authentication_error"),
            (
                Reason::TokenRevoked,
                S::UNAUTHORIZED,
                "authentication_error",
            ),
            (
                Reason::ConflictingCredentials,
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                Reason::InvalidRequest("x"),
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                Reason::ModelNotAllowed,
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (Reason::DepthExceeded, S::FORBIDDEN, "permission_error"),
            (Reason::PrincipalDisabled, S::FORBIDDEN, "permission_error"),
            (Reason::ViaUnknown, S::FORBIDDEN, "permission_error"),
            (Reason::NotDeclared, S::FORBIDDEN, "permission_error"),
            (Reason::NotPermitted, S::FORBIDDEN, "permission_error"),
            (Reason::HookNotCallable, S::FORBIDDEN, "permission_error"),
            (Reason::WrongKind, S::FORBIDDEN, "permission_error"),
            (Reason::AnonymousDenied, S::FORBIDDEN, "permission_error"),
            (Reason::TargetUnknown, S::FORBIDDEN, "permission_error"),
            (Reason::NotFound, S::NOT_FOUND, "not_found_error"),
            (
                Reason::MethodNotAllowed,
                S::METHOD_NOT_ALLOWED,
                "not_found_error",
            ),
            (
                Reason::BodyTooLarge,
                S::PAYLOAD_TOO_LARGE,
                "request_too_large",
            ),
            (
                Reason::BudgetExceeded,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::QuotaExceeded {
                    retry_after_secs: 3,
                },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::ConcurrencyCap,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::BodyReadTimeout,
                S::REQUEST_TIMEOUT,
                "request_timeout",
            ),
            (Reason::UpstreamTransport, S::BAD_GATEWAY, "api_error"),
            (Reason::GatewayTimeout, S::GATEWAY_TIMEOUT, "timeout_error"),
            (Reason::Internal, S::INTERNAL_SERVER_ERROR, "api_error"),
        ];
        for (reason, status, ty) in cases {
            assert_eq!(reason.status(), *status, "{reason:?}");
            assert_eq!(reason.error_type(), *ty, "{reason:?}");
        }
    }

    #[tokio::test]
    async fn the_body_is_anthropic_shaped_with_a_fixed_message_and_retry_after_only_for_quota() {
        let resp = Reason::QuotaExceeded {
            retry_after_secs: 42,
        }
        .into_response();
        assert_eq!(resp.headers().get("retry-after").unwrap(), "42");
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "rate_limit_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("quota_exceeded"));
        // positive control: another refusal carries no retry-after
        assert!(Reason::NotPermitted
            .into_response()
            .headers()
            .get("retry-after")
            .is_none());
    }

    #[test]
    fn code_is_the_message_prefix_used_in_audit_rows() {
        assert_eq!(Reason::NotDeclared.code(), "not_declared");
        assert_eq!(Reason::TurnEnded.code(), "turn_ended");
    }

    #[test]
    fn operation_not_configured_is_a_404_not_found_error() {
        let r = Reason::OperationNotConfigured;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.error_type(), "not_found_error");
        assert_eq!(r.code(), "operation_not_configured");
    }
}

//! `POST /v1/messages` (spec §4.8). Task 9: request validation (§4.7 step 3a)
//! and the handler skeleton up to the placeholder; Task 10 adds the upstream.
use super::error::Reason;
use super::{admit, authenticate, GatewayConfig, GatewayState, Target, BODY_CAP_BYTES};
use crate::quota::QuotaKind;
use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

// Read by Task 10's `perform`; Task 10 deletes this allow.
#[allow(dead_code)]
pub(crate) struct ParsedRequest {
    pub model: String,
    pub stream: bool,
}

/// §4.7 step 3a / §4.8: the body must parse as a JSON object; `model` a
/// string in the allow-list; `max_tokens` an integer <= the cap (absent or
/// larger -> 400); `messages` an array. No other inspection -- the body is
/// forwarded byte-for-byte.
pub(crate) fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedRequest, Reason> {
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    let model = obj
        .get("model")
        .and_then(|m| m.as_str())
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: model must be a string",
        ))?;
    if !config.allowed_models.iter().any(|m| m == model) {
        return Err(Reason::ModelNotAllowed);
    }
    let max_tokens =
        obj.get("max_tokens")
            .and_then(|m| m.as_u64())
            .ok_or(Reason::InvalidRequest(
                "invalid_request_error: max_tokens must be an integer",
            ))?;
    if max_tokens > config.max_tokens_cap {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: max_tokens exceeds the gateway cap",
        ));
    }
    if !obj.get("messages").is_some_and(|m| m.is_array()) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: messages must be an array",
        ));
    }
    Ok(ParsedRequest {
        model: model.to_string(),
        stream: obj.get("stream").and_then(|s| s.as_bool()).unwrap_or(false),
    })
}

/// `to_bytes` reports over-cap as a `LengthLimitError` somewhere in the source
/// chain; everything else is the client's transport failing.
fn classify_read_error(e: &axum::Error) -> Reason {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.to_string().contains("length limit exceeded") {
            return Reason::BodyTooLarge;
        }
        cur = err.source();
    }
    Reason::InvalidRequest("invalid_request_error: the request body could not be read")
}

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    // Step 1: concurrency permit, then the body cap -- both BEFORE authentication.
    let permit = state.permits.clone().try_acquire_owned().map_err(|_| {
        tracing::warn!(
            reason = Reason::ConcurrencyCap.code(),
            "gateway request refused"
        );
        Reason::ConcurrencyCap
    })?;
    // A declared Content-Length over the cap is refused without reading a byte.
    let declared_len = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared_len.is_some_and(|n| n > BODY_CAP_BYTES as u64) {
        tracing::warn!(
            reason = Reason::BodyTooLarge.code(),
            "gateway request refused"
        );
        return Err(Reason::BodyTooLarge);
    }
    // The permit is held across this read, so it has a deadline (slowloris).
    // Over-cap -> 413; a stalled client -> 408; any other read error (client
    // abort, malformed framing) -> 400. No whole-request timeout: SSE streams.
    let bytes = match tokio::time::timeout(
        state.body_read_timeout,
        axum::body::to_bytes(body, BODY_CAP_BYTES),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            let reason = classify_read_error(&e);
            tracing::warn!(reason = reason.code(), "gateway request refused");
            return Err(reason);
        }
        Err(_elapsed) => {
            tracing::warn!(
                reason = Reason::BodyReadTimeout.code(),
                "gateway request refused"
            );
            return Err(Reason::BodyReadTimeout);
        }
    };
    // Steps 2-3.
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway request refused before a verified principal"
        );
    })?;
    // Step 3a: cheap, in-memory, before any DB work.
    let parsed = validate(&state.config, &bytes)?;
    // Steps 4-9.
    let admitted = admit(state, claims, Target::Llm, Some(QuotaKind::LlmCall), false).await?;
    perform(state, admitted, parsed, bytes, headers, permit).await
}

/// Task 9 placeholder (replaced by Task 10's upstream call).
async fn perform(
    _state: &Arc<GatewayState>,
    _admitted: super::Admitted,
    _parsed: ParsedRequest,
    _body: bytes::Bytes,
    _headers: HeaderMap,
    _permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Reason> {
    Err(Reason::NotImplemented)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            allowed_models: vec!["m".into()],
            max_tokens_cap: 100,
            max_nested_calls_per_turn: 32,
            max_depth: 3,
        }
    }
    fn check(v: serde_json::Value) -> Result<ParsedRequest, Reason> {
        validate(&cfg(), v.to_string().as_bytes())
    }
    fn is_invalid(r: Result<ParsedRequest, Reason>) -> bool {
        matches!(r, Err(Reason::InvalidRequest(_)))
    }

    #[tokio::test]
    async fn read_errors_are_413_only_for_over_cap_and_400_otherwise() {
        let over = axum::body::to_bytes(Body::from(vec![0u8; 10]), 5)
            .await
            .unwrap_err();
        assert_eq!(classify_read_error(&over), Reason::BodyTooLarge);
        // Positive control: the other branch is reachable (a body stream that errors).
        let broken = Body::from_stream(futures::stream::iter(vec![
            Ok(bytes::Bytes::from_static(b"ab")),
            Err(std::io::Error::other("client aborted")),
        ]));
        let err = axum::body::to_bytes(broken, 1000).await.unwrap_err();
        assert!(matches!(
            classify_read_error(&err),
            Reason::InvalidRequest(_)
        ));
    }

    #[test]
    fn max_tokens_boundaries_are_exact() {
        let ok = |n: serde_json::Value| {
            check(serde_json::json!({"model":"m","max_tokens":n,"messages":[]}))
        };
        assert!(ok(100.into()).is_ok(), "== cap");
        assert!(ok(0.into()).is_ok(), "0 is allowed");
        assert!(is_invalid(ok(101.into())), "cap + 1");
        assert!(is_invalid(ok((-1).into())), "negative");
        assert!(is_invalid(ok(serde_json::json!(1.5))), "float");
        assert!(is_invalid(ok(serde_json::json!("10"))), "string");
        assert!(
            is_invalid(check(serde_json::json!({"model":"m","messages":[]}))),
            "absent"
        );
    }

    #[test]
    fn model_messages_and_shape_rules() {
        assert!(check(serde_json::json!({"model":"m","max_tokens":1,"messages":[]})).is_ok());
        assert_eq!(
            check(serde_json::json!({"model":"x","max_tokens":1,"messages":[]})).err(),
            Some(Reason::ModelNotAllowed)
        );
        assert!(is_invalid(check(
            serde_json::json!({"model":5,"max_tokens":1,"messages":[]})
        )));
        assert!(is_invalid(check(
            serde_json::json!({"model":"m","max_tokens":1})
        )));
        assert!(is_invalid(check(
            serde_json::json!({"model":"m","max_tokens":1,"messages":{}})
        )));
        assert!(is_invalid(check(serde_json::json!([1]))));
        assert!(is_invalid(validate(&cfg(), b"{nope")));
    }

    #[test]
    fn stream_is_parsed_and_defaults_false() {
        let s = |extra: serde_json::Value| {
            let mut v = serde_json::json!({"model":"m","max_tokens":1,"messages":[]});
            if !extra.is_null() {
                v["stream"] = extra;
            }
            check(v).unwrap().stream
        };
        assert!(s(true.into()));
        assert!(!s(false.into()));
        assert!(!s(serde_json::Value::Null), "absent");
        assert!(!s(serde_json::json!("true")), "non-bool is false");
    }
}

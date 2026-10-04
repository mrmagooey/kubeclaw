//! `POST /v1/messages` (spec §4.8). Task 9: request validation (§4.7 step 3a)
//! and the handler; the upstream call is a verbatim pass-through (§4.8).
use super::error::Reason;
use super::{admit, authenticate, GatewayConfig, GatewayState, Target, BODY_CAP_BYTES};
use crate::quota::QuotaKind;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use kubeclaw_broker::DelegationMode;
use std::sync::Arc;

const REQUEST_ID: HeaderName = HeaderName::from_static("request-id");

/// Longest upstream `request-id` the gateway will echo or log (real ones are ~30 bytes).
const MAX_REQUEST_ID_BYTES: usize = 128;

/// The upstream `request-id`, dropped when it is longer than the bound.
fn bounded_request_id(v: Option<&axum::http::HeaderValue>) -> Option<&axum::http::HeaderValue> {
    v.filter(|v| v.len() <= MAX_REQUEST_ID_BYTES)
}

pub(crate) struct ParsedRequest {
    pub model: String,
    pub stream: bool,
}

/// Parser-differential guard. `serde_json::Value` keeps the LAST of a repeated
/// key, but the original bytes are forwarded verbatim and the upstream may honour
/// the FIRST, so a duplicate `model`/`max_tokens` could pass the allow-list and
/// cap here yet run differently there. Any repeated TOP-LEVEL key is refused.
/// With `CHECK_PARAMS` (the `/mcp` variant) a repeated key inside the top-level
/// `params` object is refused too, since it carries the authorization-relevant
/// `name`. Every other nested object (e.g. inside `messages` or `tools`) is
/// never inspected by the gateway, so repeats there cannot change an
/// authorization decision. The body is not re-serialized.
struct UniqueTopLevelKeys<const CHECK_PARAMS: bool>;

/// A nested value checked for repeated keys when it is an object (anything else passes).
struct UniqueKeysIfObject;

macro_rules! accept_scalars {
    ($($f:ident($t:ty)),*) => {$(
        fn $f<E>(self, _: $t) -> Result<Self::Value, E> { Ok(UniqueKeysIfObject) }
    )*};
}

impl<'de> serde::Deserialize<'de> for UniqueKeysIfObject {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = UniqueKeysIfObject;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            accept_scalars!(
                visit_bool(bool),
                visit_i64(i64),
                visit_u64(u64),
                visit_f64(f64),
                visit_str(&str)
            );
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueKeysIfObject)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut s: A,
            ) -> Result<Self::Value, A::Error> {
                while s.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(UniqueKeysIfObject)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut m: A,
            ) -> Result<Self::Value, A::Error> {
                let mut seen = std::collections::HashSet::new();
                while let Some(k) = m.next_key::<String>()? {
                    if !seen.insert(k) {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                    m.next_value::<serde::de::IgnoredAny>()?;
                }
                Ok(UniqueKeysIfObject)
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de, const CHECK_PARAMS: bool> serde::Deserialize<'de> for UniqueTopLevelKeys<CHECK_PARAMS> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<const P: bool>;
        impl<'de, const P: bool> serde::de::Visitor<'de> for V<P> {
            type Value = UniqueTopLevelKeys<P>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut m: A,
            ) -> Result<Self::Value, A::Error> {
                let mut seen = std::collections::HashSet::new();
                while let Some(k) = m.next_key::<String>()? {
                    let is_params = P && k == "params";
                    if !seen.insert(k) {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                    if is_params {
                        m.next_value::<UniqueKeysIfObject>()?;
                    } else {
                        m.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(UniqueTopLevelKeys)
            }
        }
        d.deserialize_map(V::<CHECK_PARAMS>)
    }
}

pub(crate) fn has_duplicate_top_level_key(body: &[u8]) -> bool {
    serde_json::from_slice::<UniqueTopLevelKeys<false>>(body).is_err()
}

/// `/mcp` variant: also refuses a repeated key inside the `params` object, which
/// carries the authorization-relevant `name` (same parser-differential reasoning).
pub(crate) fn has_duplicate_key_in_request_or_params(body: &[u8]) -> bool {
    serde_json::from_slice::<UniqueTopLevelKeys<true>>(body).is_err()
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
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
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

/// Step 1's body read, shared with `/mcp`. A declared Content-Length over the cap is
/// refused without reading a byte. The caller's in-flight permit is held across the
/// read, so it has a deadline (slowloris). Over-cap -> 413; a stalled client -> 408;
/// any other read error (client abort, malformed framing) -> 400. No whole-request
/// timeout: SSE streams.
pub(crate) async fn read_capped_body(
    state: &GatewayState,
    headers: &HeaderMap,
    body: Body,
) -> Result<bytes::Bytes, Reason> {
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
    match tokio::time::timeout(
        state.body_read_timeout,
        axum::body::to_bytes(body, BODY_CAP_BYTES),
    )
    .await
    {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => {
            let reason = classify_read_error(&e);
            tracing::warn!(reason = reason.code(), "gateway request refused");
            Err(reason)
        }
        Err(_elapsed) => {
            tracing::warn!(
                reason = Reason::BodyReadTimeout.code(),
                "gateway request refused"
            );
            Err(Reason::BodyReadTimeout)
        }
    }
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
    let bytes = read_capped_body(state, &headers, body).await?;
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

pub(crate) const MAX_BUFFERED_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Reads usage out of one SSE event block for the LOG LINE only.
/// `llm::anthropic::decode_sse_event` is not reused: it yields only the
/// cache-summed prompt size and never reads `message_delta`'s
/// `output_tokens`; the gateway wants the raw pair.
pub(crate) fn scan_sse_block(block: &str, usage: &mut Usage) {
    let Some(data) = block
        .lines()
        .find_map(|l| l.strip_prefix("data: ").or_else(|| l.strip_prefix("data:")))
    else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
        return;
    };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("message_start") => {
            if let Some(n) = v["message"]["usage"]["input_tokens"].as_u64() {
                usage.input_tokens = Some(n);
            }
        }
        Some("message_delta") => {
            if let Some(n) = v["usage"]["output_tokens"].as_u64() {
                usage.output_tokens = Some(n);
            }
        }
        _ => {}
    }
}

pub(crate) fn usage_from_message_json(body: &[u8]) -> Usage {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Usage::default();
    };
    Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64(),
        output_tokens: v["usage"]["output_tokens"].as_u64(),
    }
}

/// One request's log context; `emit` writes the structured completion line.
struct LlmLog {
    sub: String,
    via: String,
    mode: &'static str,
    model: String,
    status: u16,
    /// The upstream's `request-id` response header, when it sent one.
    request_id: Option<String>,
}

impl LlmLog {
    fn emit(&self, usage: Usage) {
        // `Option<u64>` records nothing when `None`: absent usage is omitted, never 0.
        // String fields use Display (`%`) so they print unquoted.
        tracing::info!(
            target: "gateway.llm",
            sub = %self.sub, via = %self.via, mode = %self.mode, model = %self.model,
            status = self.status, request_id = self.request_id.as_deref().map(tracing::field::display),
            input_tokens = usage.input_tokens, output_tokens = usage.output_tokens,
            "gateway llm request completed"
        );
    }
}

/// Owns what must live exactly as long as a streamed response: the
/// concurrency permit and the log context. Dropped on normal end AND on
/// client disconnect -- so the permit is released and the line still logs.
struct StreamGuard {
    log: LlmLog,
    usage: Usage,
    buf: String,
    scanning: bool,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl StreamGuard {
    fn scan(&mut self, chunk: &[u8]) {
        if !self.scanning {
            return;
        }
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        // Bounded like the coordinator's own SSE reader: never abort the
        // caller's stream over a scan problem, just stop scanning.
        if self.buf.len() > crate::llm::anthropic::MAX_SSE_BUFFER_BYTES {
            self.scanning = false;
            self.buf.clear();
            return;
        }
        while let Some(pos) = self.buf.find("\n\n") {
            let block: String = self.buf.drain(..pos + 2).collect();
            scan_sse_block(&block, &mut self.usage);
        }
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.log.emit(self.usage);
    }
}

async fn perform(
    state: &Arc<GatewayState>,
    admitted: super::Admitted,
    parsed: ParsedRequest,
    body: bytes::Bytes,
    headers: HeaderMap,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Reason> {
    // The ONLY caller header that travels upstream.
    let version = headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok());
    let upstream = state.upstream.forward(body, version).await.map_err(|e| {
        tracing::warn!(error = ?e, "gateway upstream call failed");
        Reason::UpstreamTransport
    })?;
    let status = upstream.status();
    let mut builder = Response::builder().status(status);
    // Pass through exactly content-type, retry-after and request-id; nothing else.
    if let Some(ct) = upstream.headers().get(CONTENT_TYPE) {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    if let Some(ra) = upstream.headers().get(RETRY_AFTER) {
        builder = builder.header(RETRY_AFTER, ra);
    }
    // Plus the upstream's `request-id`, so a caller can quote it in a support request.
    let request_id = bounded_request_id(upstream.headers().get(REQUEST_ID));
    if let Some(id) = request_id {
        builder = builder.header(REQUEST_ID, id);
    }
    let log = LlmLog {
        sub: admitted.claims.sub.clone(),
        via: admitted.via.clone(),
        mode: match admitted.claims.mode {
            DelegationMode::Turn => "turn",
            DelegationMode::Service => "service",
        },
        model: parsed.model,
        status: status.as_u16(),
        request_id: request_id.and_then(|v| v.to_str().ok()).map(str::to_string),
    };

    if status.is_success() && parsed.stream {
        let mut guard = StreamGuard {
            log,
            usage: Usage::default(),
            buf: String::new(),
            scanning: true,
            _permit: permit,
        };
        let tee = async_stream::stream! {
            let mut upstream = Box::pin(upstream.bytes_stream());
            while let Some(chunk) = upstream.next().await {
                match chunk {
                    Ok(bytes) => {
                        guard.scan(&bytes);
                        yield Ok::<bytes::Bytes, std::io::Error>(bytes);
                    }
                    Err(e) => {
                        yield Err(std::io::Error::other(e));
                        break;
                    }
                }
            }
        };
        return builder
            .body(Body::from_stream(tee))
            .map_err(|_| Reason::Internal);
    }

    // Buffered (non-streaming, or any non-2xx): up to 8 MiB, larger -> 502.
    let mut collected: Vec<u8> = Vec::new();
    let mut stream = Box::pin(upstream.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Reason::UpstreamTransport)?;
        if collected.len() + chunk.len() > MAX_BUFFERED_RESPONSE_BYTES {
            return Err(Reason::UpstreamTransport);
        }
        collected.extend_from_slice(&chunk);
    }
    let usage = if status.is_success() {
        usage_from_message_json(&collected)
    } else {
        Usage::default()
    };
    log.emit(usage);
    drop(permit);
    builder
        .body(Body::from(collected))
        .map_err(|_| Reason::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_id_is_dropped_when_over_128_bytes() {
        let ok = axum::http::HeaderValue::from_str(&"a".repeat(128)).unwrap();
        let long = axum::http::HeaderValue::from_str(&"a".repeat(129)).unwrap();
        assert_eq!(bounded_request_id(Some(&ok)), Some(&ok), "128 is kept");
        assert_eq!(bounded_request_id(Some(&long)), None, "129 is dropped");
        assert_eq!(bounded_request_id(None), None);
    }

    #[test]
    fn duplicate_detector_checks_only_the_top_level() {
        assert!(has_duplicate_top_level_key(br#"{"a":1,"a":2}"#));
        assert!(has_duplicate_top_level_key(
            br#"{"model":"x","b":{"c":1},"model":"y"}"#
        ));
        assert!(!has_duplicate_top_level_key(br#"{"a":1,"b":2}"#));
        assert!(has_duplicate_key_in_request_or_params(
            br#"{"params":{"name":1,"name":2}}"#
        ));
        assert!(has_duplicate_key_in_request_or_params(
            br#"{"params":1,"params":2}"#
        ));
        assert!(!has_duplicate_key_in_request_or_params(
            br#"{"params":{"name":1},"x":{"k":1,"k":2}}"#
        ));
        assert!(!has_duplicate_key_in_request_or_params(
            br#"{"params":[1,{"a":1}],"id":null}"#
        ));
        assert!(!has_duplicate_top_level_key(
            br#"{"params":{"name":1,"name":2}}"#
        ));
        // nested repeats are allowed (top-level only)
        assert!(!has_duplicate_top_level_key(
            br#"{"m":[{"k":1,"k":2}],"o":{"x":1,"x":2}}"#
        ));
        assert!(matches!(
            validate(
                &cfg(),
                br#"{"model":"m","max_tokens":1,"messages":[],"model":"m"}"#
            ),
            Err(Reason::InvalidRequest(_))
        ));
    }

    #[test]
    fn scan_sse_block_reads_input_from_message_start_and_output_from_message_delta() {
        let mut u = Usage::default();
        scan_sse_block("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":5}}}\n\n", &mut u);
        assert_eq!(
            u,
            Usage {
                input_tokens: Some(12),
                output_tokens: None
            },
            "raw input_tokens; cache fields are not summed here"
        );
        scan_sse_block("event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n\n", &mut u);
        scan_sse_block("event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\n", &mut u);
        assert_eq!(u.output_tokens, Some(9), "the last message_delta wins");
        // ignored / malformed blocks leave usage untouched
        let before = u;
        for junk in [
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "data: not json\n\n",
            "no data line\n\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":-1}}}\n\n",
        ] {
            scan_sse_block(junk, &mut u);
        }
        assert_eq!(u, before);
    }

    #[test]
    fn usage_from_message_json_reads_both_fields_and_ignores_anything_else() {
        assert_eq!(
            usage_from_message_json(br#"{"usage":{"input_tokens":7,"output_tokens":3}}"#),
            Usage {
                input_tokens: Some(7),
                output_tokens: Some(3)
            }
        );
        assert_eq!(
            usage_from_message_json(br#"{"usage":{"input_tokens":7}}"#),
            Usage {
                input_tokens: Some(7),
                output_tokens: None
            }
        );
        for none in [
            &br#"{"type":"message"}"#[..],
            b"not json",
            br#"{"usage":"x"}"#,
            br#"{"usage":{"input_tokens":1.5}}"#,
        ] {
            assert_eq!(usage_from_message_json(none), Usage::default());
        }
    }

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            allowed_models: vec!["m".into()],
            max_tokens_cap: 100,
            max_nested_calls_per_turn: 32,
            max_depth: 3,
            identity_token_max_bytes: 4096,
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

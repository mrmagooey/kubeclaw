//! `POST /v1/embeddings` (docs/specs/2026-10-05-v2-gateway-embeddings.md §3): an
//! OpenAI-compatible embeddings call under the gateway's usual intersection, budget, quota
//! and audit. The body is forwarded VERBATIM; this module only validates it (§3.2), names its
//! upstream and quota kind, and reads usage for the log line. Everything else is the shared
//! pipeline in `operation.rs`.
use super::error::{ErrorShape, Reason};
use super::messages::has_duplicate_top_level_key;
use super::operation::{Operation, RequestLog};
use super::{GatewayConfig, GatewayState, Target};
use crate::llm::upstream::UpstreamRoute;
use crate::quota::QuotaKind;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

/// `input` array bound (spec §3.2).
pub(crate) const MAX_INPUT_ITEMS: usize = 256;
/// `dimensions` bound (spec §3.2).
pub(crate) const MAX_DIMENSIONS: u64 = 65_536;
/// OpenAI echoes its request id as `x-request-id`.
const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

const ITEMS_MSG: &str =
    "invalid_request_error: input items must be non-empty strings or non-empty arrays of integers";

pub(crate) struct ParsedEmbeddings {
    pub model: String,
}

/// Usage for the log line only (never metering, risk 154): absent => omitted, never invented.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub prompt_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

fn bad(msg: &'static str) -> Reason {
    Reason::InvalidRequest(msg)
}

/// A non-empty string, or a non-empty array of integers each `0..=u32::MAX` (token ids).
fn item_ok(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.is_empty(),
        Value::Array(t) => {
            !t.is_empty()
                && t.iter()
                    .all(|n| n.as_u64().is_some_and(|n| n <= u64::from(u32::MAX)))
        }
        _ => false,
    }
}

fn validate_input(input: Option<&Value>) -> Result<(), Reason> {
    match input {
        None => Err(bad("invalid_request_error: input is required")),
        Some(Value::String(s)) if s.is_empty() => {
            Err(bad("invalid_request_error: input must not be empty"))
        }
        Some(Value::String(_)) => Ok(()),
        Some(Value::Array(items)) => {
            if items.is_empty() || items.len() > MAX_INPUT_ITEMS {
                return Err(bad(
                    "invalid_request_error: input must have between 1 and 256 items",
                ));
            }
            if items.iter().all(item_ok) {
                Ok(())
            } else {
                Err(bad(ITEMS_MSG))
            }
        }
        Some(_) => Err(bad(
            "invalid_request_error: input must be a string or an array",
        )),
    }
}

/// Spec §3.2, in the table's order; all in memory (pipeline step 3a).
pub(crate) fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedEmbeddings, Reason> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| bad("invalid_request_error: body is not valid JSON"))?;
    let obj = v
        .as_object()
        .ok_or(bad("invalid_request_error: body must be a JSON object"))?;
    if has_duplicate_top_level_key(body) {
        return Err(bad(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or(bad("invalid_request_error: model must be a string"))?;
    // `route()` answered `operation_not_configured` before this; fail closed regardless.
    let emb = config
        .embeddings
        .as_ref()
        .ok_or(Reason::OperationNotConfigured)?;
    // Exact match: no trim, no case-folding (spec D3).
    if !emb.models.iter().any(|m| m == model) {
        return Err(Reason::ModelNotAllowed);
    }
    validate_input(obj.get("input"))?;
    if let Some(f) = obj.get("encoding_format") {
        if !matches!(f.as_str(), Some("float" | "base64")) {
            return Err(bad(
                "invalid_request_error: encoding_format must be \"float\" or \"base64\"",
            ));
        }
    }
    if let Some(d) = obj.get("dimensions") {
        if !d
            .as_u64()
            .is_some_and(|n| (1..=MAX_DIMENSIONS).contains(&n))
        {
            return Err(bad(
                "invalid_request_error: dimensions must be an integer between 1 and 65536",
            ));
        }
    }
    if obj.get("user").is_some_and(|u| !u.is_string()) {
        return Err(bad("invalid_request_error: user must be a string"));
    }
    Ok(ParsedEmbeddings {
        model: model.to_string(),
    })
}

pub(crate) fn usage_from_embeddings_json(body: &[u8]) -> Usage {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Usage::default();
    };
    Usage {
        prompt_tokens: v["usage"]["prompt_tokens"].as_u64(),
        total_tokens: v["usage"]["total_tokens"].as_u64(),
    }
}

/// `POST /v1/embeddings` as a gateway operation (spec §4).
pub(crate) struct Embeddings;

impl Operation for Embeddings {
    type Parsed = ParsedEmbeddings;
    type Usage = Usage;
    const NAME: &'static str = "embeddings";
    const ERROR_SHAPE: ErrorShape = ErrorShape::OpenAi;
    const REQUEST_ID_HEADER: HeaderName = REQUEST_ID;
    const OVERSIZE: Reason = Reason::UpstreamResponseTooLarge;

    fn target() -> Target {
        Target::Embeddings
    }
    fn quota_kind() -> QuotaKind {
        QuotaKind::EmbeddingCall
    }
    fn route(state: &GatewayState) -> Result<UpstreamRoute, Reason> {
        let e = state
            .config
            .embeddings
            .as_ref()
            .ok_or(Reason::OperationNotConfigured)?;
        Ok(UpstreamRoute {
            entry_id: e.upstream.clone(),
            path: e.path.clone(),
        })
    }
    fn max_response_bytes(state: &GatewayState) -> usize {
        // 0 (everything is over the cap) if somehow unconfigured: never "unlimited".
        state
            .config
            .embeddings
            .as_ref()
            .map_or(0, |e| e.max_response_bytes)
    }
    fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedEmbeddings, Reason> {
        validate(config, body)
    }
    fn model(parsed: &ParsedEmbeddings) -> &str {
        &parsed.model
    }
    fn wants_stream(_parsed: &ParsedEmbeddings) -> bool {
        false
    }
    fn forward_headers(_caller: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
        // Nothing the caller sent -- in particular never its Authorization -- travels upstream.
        Vec::new()
    }
    fn usage_from_body(body: &[u8]) -> Usage {
        usage_from_embeddings_json(body)
    }
    fn scan_sse_block(_block: &str, _usage: &mut Usage) {}
    fn log_completed(log: &RequestLog, usage: Usage) {
        // `Option<u64>` records nothing when `None`: absent usage is omitted, never 0.
        tracing::info!(
            target: "gateway.embeddings",
            sub = %log.sub, via = %log.via, mode = %log.mode, model = %log.model,
            status = log.status, request_id = log.request_id.as_deref().map(tracing::field::display),
            prompt_tokens = usage.prompt_tokens, total_tokens = usage.total_tokens,
            "gateway embeddings request completed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::EmbeddingsConfig;

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            allowed_models: vec![],
            max_tokens_cap: 1,
            max_nested_calls_per_turn: 1,
            max_depth: 1,
            identity_token_max_bytes: 4096,
            embeddings: Some(EmbeddingsConfig {
                upstream: "embeddings".into(),
                path: "/v1/embeddings".into(),
                models: vec!["m".into(), "m-2".into()],
                max_response_bytes: 1024,
            }),
        }
    }
    fn v(body: serde_json::Value) -> Result<ParsedEmbeddings, Reason> {
        validate(&cfg(), body.to_string().as_bytes())
    }
    fn is_invalid(r: Result<ParsedEmbeddings, Reason>) -> bool {
        matches!(r, Err(Reason::InvalidRequest(_)))
    }
    fn input(i: serde_json::Value) -> Result<ParsedEmbeddings, Reason> {
        v(serde_json::json!({"model": "m", "input": i}))
    }

    /// Spec §3.2, input rows and boundaries.
    #[test]
    fn input_shapes_and_bounds_follow_the_table() {
        for ok in [
            serde_json::json!("x"),
            serde_json::json!(["a"]),
            serde_json::json!(["a", "b"]),
            serde_json::json!([[1, 2], [3]]),
            serde_json::json!(["a", [1]]),
            serde_json::json!([[0], [4294967295u64]]),
            serde_json::json!(vec!["x"; 256]),
        ] {
            assert!(input(ok.clone()).is_ok(), "{ok} must be accepted");
        }
        for bad in [
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!(vec!["x"; 257]),
            serde_json::json!([""]),
            serde_json::json!([[]]),
            serde_json::json!([1, 2, 3]),
            serde_json::json!([[1.5]]),
            serde_json::json!([[-1]]),
            serde_json::json!([[4294967296u64]]),
            serde_json::json!([[1, "a"]]),
            serde_json::json!(5),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!({"a": 1}),
            serde_json::json!([null]),
            serde_json::json!([{"a": 1}]),
        ] {
            assert!(is_invalid(input(bad.clone())), "{bad} must be refused");
        }
        assert!(
            is_invalid(v(serde_json::json!({"model": "m"}))),
            "input is required"
        );
    }

    /// Spec §3.2: exact model match, in the table's order, before any input check.
    #[test]
    fn the_model_must_match_exactly_and_is_checked_first() {
        assert_eq!(
            v(serde_json::json!({"model": "m", "input": "x"}))
                .unwrap()
                .model,
            "m"
        );
        assert!(v(serde_json::json!({"model": "m-2", "input": "x"})).is_ok());
        for bad in ["M", " m", "m ", "m\n", "m-3", "", "m\u{0}"] {
            assert_eq!(
                v(serde_json::json!({"model": bad, "input": "x"})).err(),
                Some(Reason::ModelNotAllowed),
                "{bad:?}"
            );
        }
        for not_string in [
            serde_json::json!(5),
            serde_json::json!(null),
            serde_json::json!(["m"]),
        ] {
            assert!(is_invalid(v(
                serde_json::json!({"model": not_string, "input": "x"})
            )));
        }
        assert!(
            is_invalid(v(serde_json::json!({"input": "x"}))),
            "absent model"
        );
        // a bad model beats a bad input (table order)
        assert_eq!(
            v(serde_json::json!({"model": "nope", "input": 5})).err(),
            Some(Reason::ModelNotAllowed)
        );
    }

    /// Parser differential: a repeated top-level key is refused (the upstream may honour the
    /// FIRST `model`, `Value` keeps the LAST). Mutation 6 must make this fail.
    #[test]
    fn duplicate_top_level_keys_are_refused() {
        assert!(is_invalid(validate(
            &cfg(),
            br#"{"model":"m","input":"x","model":"evil"}"#
        )));
        assert!(is_invalid(validate(
            &cfg(),
            br#"{"model":"m","input":"a","input":"b"}"#
        )));
        // nested repeats are never inspected (only the top level decides authorization)
        assert!(validate(
            &cfg(),
            br#"{"model":"m","input":"x","extra":{"k":1,"k":2}}"#
        )
        .is_ok());
        assert!(is_invalid(validate(&cfg(), b"{nope")));
        assert!(is_invalid(validate(&cfg(), b"[1]")));
    }

    #[test]
    fn optional_fields_are_type_checked_and_unknown_fields_pass() {
        let with = |k: &str, val: serde_json::Value| {
            let mut b = serde_json::json!({"model": "m", "input": "x"});
            b[k] = val;
            v(b)
        };
        for ok in ["float", "base64"] {
            assert!(with("encoding_format", serde_json::json!(ok)).is_ok());
        }
        for bad in [
            serde_json::json!("int8"),
            serde_json::json!(1),
            serde_json::json!(null),
        ] {
            assert!(is_invalid(with("encoding_format", bad)));
        }
        for ok in [1u64, 1536, 65_536] {
            assert!(with("dimensions", serde_json::json!(ok)).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::json!(0),
            serde_json::json!(65_537),
            serde_json::json!("3"),
            serde_json::json!(1.5),
            serde_json::json!(-1),
            serde_json::json!(null),
        ] {
            assert!(is_invalid(with("dimensions", bad)));
        }
        assert!(with("user", serde_json::json!("u-1")).is_ok());
        for bad in [serde_json::json!(1), serde_json::json!(null)] {
            assert!(is_invalid(with("user", bad)));
        }
        assert!(
            with("x_anything", serde_json::json!({"a": [1, 2]})).is_ok(),
            "unknown fields pass through"
        );
    }

    #[test]
    fn a_configless_gateway_never_validates() {
        let mut c = cfg();
        c.embeddings = None;
        assert_eq!(
            validate(&c, br#"{"model":"m","input":"x"}"#).err(),
            Some(Reason::OperationNotConfigured),
            "fail closed, never an unlimited default"
        );
    }

    #[test]
    fn usage_is_read_only_from_well_typed_non_negative_integers() {
        assert_eq!(
            usage_from_embeddings_json(br#"{"usage":{"prompt_tokens":5,"total_tokens":7}}"#),
            Usage {
                prompt_tokens: Some(5),
                total_tokens: Some(7)
            }
        );
        assert_eq!(
            usage_from_embeddings_json(br#"{"usage":{"prompt_tokens":5}}"#),
            Usage {
                prompt_tokens: Some(5),
                total_tokens: None
            }
        );
        for none in [
            &br#"{"object":"list"}"#[..],
            b"not json",
            br#"{"usage":"x"}"#,
            br#"{"usage":{"prompt_tokens":-1,"total_tokens":1.5}}"#,
            br#"{"usage":{"prompt_tokens":"5"}}"#,
        ] {
            assert_eq!(usage_from_embeddings_json(none), Usage::default());
        }
    }

    #[test]
    fn the_operation_declares_its_wire_contract() {
        assert_eq!(Embeddings::NAME, "embeddings");
        assert!(matches!(Embeddings::target(), Target::Embeddings));
        assert_eq!(Embeddings::quota_kind(), QuotaKind::EmbeddingCall);
        assert_eq!(Embeddings::OVERSIZE, Reason::UpstreamResponseTooLarge);
        assert_eq!(Embeddings::ERROR_SHAPE, ErrorShape::OpenAi);
        assert!(!Embeddings::wants_stream(&ParsedEmbeddings {
            model: "m".into()
        }));
        // No caller header is derived for the upstream, whatever the caller sent.
        let mut h = HeaderMap::new();
        for (k, val) in [
            ("authorization", "Bearer x"),
            ("x-api-key", "k"),
            ("openai-organization", "o"),
        ] {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                val.parse().unwrap(),
            );
        }
        assert!(Embeddings::forward_headers(&h).is_empty());
    }
}

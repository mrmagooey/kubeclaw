//! `POST /v1/messages` (spec §4.8): request validation (§4.7 step 3a), the `Messages` operation
//! (the shared handler, forward, pass-through and SSE tee live in `operation.rs`), the capped
//! body read and the duplicate-key guards shared with `/v1/embeddings` and `/mcp`.
use super::error::{ErrorShape, Reason};
use super::operation::{Operation, RequestLog};
use super::wire::{check_tool_policy, has_duplicate_top_level_key};
use super::{GatewayConfig, GatewayState, Target};
use crate::llm::anthropic::ANTHROPIC_API_VERSION;
use crate::llm::upstream::UpstreamRoute;
use crate::quota::QuotaKind;
use axum::http::{HeaderMap, HeaderName, HeaderValue};

const REQUEST_ID: HeaderName = HeaderName::from_static("request-id");

pub(crate) struct ParsedRequest {
    pub model: String,
    pub stream: bool,
    /// `max_tokens`: the most output the call can produce (D11's reservation).
    pub max_output: u64,
}

/// §4.7 step 3a / §4.8: the body must parse as a JSON object; `model` a
/// string in the allow-list; `max_tokens` an integer <= the cap (absent or
/// larger -> 400); `messages` an array; `tools` and `mcp_servers` per D8 (`check_tools`).
/// No other inspection -- the body is forwarded byte-for-byte, a refused request is never rewritten.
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
    check_tool_policy(body, &config.messages_server_tools, false)?;
    Ok(ParsedRequest {
        model: model.to_string(),
        stream: obj.get("stream").and_then(|s| s.as_bool()).unwrap_or(false),
        max_output: max_tokens,
    })
}

pub(crate) const MAX_BUFFERED_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// `cache_creation_input_tokens` / `cache_read_input_tokens` (absent = 0 when the call is recorded); the log line ignores them.
    pub cache_creation_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

/// Reads usage out of one SSE event block for the log line and the usage ledger.
/// `llm::anthropic::decode_sse_event` is not reused: it yields only the
/// cache-summed prompt size; the gateway wants the raw figures.
/// `message_start` gives the input and cache counts and `message_delta` the
/// output count. A `message_delta` that also carries `input_tokens` or a cache
/// field sets that figure to the larger of the earlier value and the delta's:
/// the counts are cumulative, some Anthropic-compatible servers send zeros at
/// `message_start` and the real counts only in the delta, and others send zeros in
/// the delta, so a delta never lowers a count. A field the delta leaves out keeps
/// its earlier value.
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
                usage.cache_creation_tokens =
                    v["message"]["usage"]["cache_creation_input_tokens"].as_u64();
                usage.cache_read_tokens = v["message"]["usage"]["cache_read_input_tokens"].as_u64();
            }
        }
        Some("message_delta") => {
            let u = &v["usage"];
            if let Some(n) = u["output_tokens"].as_u64() {
                usage.output_tokens = Some(n);
            }
            if let Some(n) = u["input_tokens"].as_u64() {
                usage.input_tokens = Some(usage.input_tokens.map_or(n, |m| m.max(n)));
            }
            if let Some(n) = u["cache_creation_input_tokens"].as_u64() {
                usage.cache_creation_tokens =
                    Some(usage.cache_creation_tokens.map_or(n, |m| m.max(n)));
            }
            if let Some(n) = u["cache_read_input_tokens"].as_u64() {
                usage.cache_read_tokens = Some(usage.cache_read_tokens.map_or(n, |m| m.max(n)));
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
        cache_creation_tokens: v["usage"]["cache_creation_input_tokens"].as_u64(),
        cache_read_tokens: v["usage"]["cache_read_input_tokens"].as_u64(),
    }
}

/// The ledger's view: `input_tokens` is required (the provider always sends it), the rest default to 0.
fn measured_from(usage: &Usage, model: &str) -> Option<crate::usage::Measured> {
    let sat = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    Some(crate::usage::Measured {
        model: model.to_string(),
        split: crate::usage::Split {
            uncached_input: sat(usage.input_tokens?),
            cache_creation: sat(usage.cache_creation_tokens.unwrap_or(0)),
            cache_read: sat(usage.cache_read_tokens.unwrap_or(0)),
            output: sat(usage.output_tokens.unwrap_or(0)),
        },
    })
}

/// `POST /v1/messages` as a gateway operation
/// (docs/specs/2026-10-05-v2-gateway-embeddings.md §4): the existing behaviour, moved
/// behind the trait with zero wire change.
pub(crate) struct Messages;

impl Operation for Messages {
    type Parsed = ParsedRequest;
    type Usage = Usage;
    const NAME: &'static str = "messages";
    const ERROR_SHAPE: ErrorShape = ErrorShape::Anthropic;
    const REQUEST_ID_HEADER: HeaderName = REQUEST_ID;
    // An over-cap response on this route has always been `upstream_unavailable`.
    const OVERSIZE: Reason = Reason::UpstreamTransport;

    fn target() -> Target {
        Target::Llm
    }
    fn quota_kind() -> QuotaKind {
        QuotaKind::LlmCall
    }
    fn route(state: &GatewayState) -> Result<UpstreamRoute, Reason> {
        Ok(state.messages_route.clone())
    }
    fn max_response_bytes(_state: &GatewayState) -> usize {
        MAX_BUFFERED_RESPONSE_BYTES
    }
    fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedRequest, Reason> {
        validate(config, body)
    }
    fn model(parsed: &ParsedRequest) -> &str {
        &parsed.model
    }
    fn wants_stream(parsed: &ParsedRequest) -> bool {
        parsed.stream
    }
    fn forward_headers(caller: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
        // The caller's anthropic-version (else the default) is the ONLY header that travels.
        let version = caller
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(ANTHROPIC_API_VERSION);
        vec![(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_str(version)
                .unwrap_or_else(|_| HeaderValue::from_static(ANTHROPIC_API_VERSION)),
        )]
    }
    fn usage_from_body(body: &[u8]) -> Usage {
        usage_from_message_json(body)
    }
    fn scan_sse_block(block: &str, usage: &mut Usage) {
        scan_sse_block(block, usage)
    }
    fn measured(usage: &Usage, model: &str) -> Option<crate::usage::Measured> {
        measured_from(usage, model)
    }
    fn reserve_estimate(parsed: &ParsedRequest, body_len: usize) -> crate::usage::Estimate {
        crate::usage::Estimate::of_body(body_len, parsed.max_output)
    }
    fn log_completed(log: &RequestLog, usage: Usage) {
        // `Option<u64>` records nothing when `None`: absent usage is omitted, never 0.
        // String fields use Display (`%`) so they print unquoted.
        tracing::info!(
            target: "gateway.llm",
            sub = %log.sub, via = %log.via, mode = %log.mode, model = %log.model,
            status = log.status, request_id = log.request_id.as_deref().map(tracing::field::display),
            input_tokens = usage.input_tokens, output_tokens = usage.output_tokens,
            "gateway llm request completed"
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_top_level_key_is_refused_by_the_messages_validator() {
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
                cache_read_tokens: Some(5),
                ..Default::default()
            },
            "raw input_tokens; cache fields are kept apart, never summed"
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

    fn start_block(usage: serde_json::Value) -> String {
        let v = serde_json::json!({"type": "message_start", "message": {"usage": usage}});
        format!("event: message_start\ndata: {v}\n\n")
    }
    fn delta_block(usage: serde_json::Value) -> String {
        let v = serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage});
        format!("event: message_delta\ndata: {v}\n\n")
    }
    fn scanned(blocks: &[String]) -> Usage {
        let mut u = Usage::default();
        for b in blocks {
            scan_sse_block(b, &mut u);
        }
        u
    }

    #[test]
    fn message_delta_input_and_cache_counts_replace_zeros_from_message_start() {
        // Some Anthropic-compatible servers send zeros at message_start and the real cumulative figures in message_delta.
        let u = scanned(&[
            start_block(serde_json::json!({"input_tokens": 0, "output_tokens": 0})),
            delta_block(serde_json::json!({
                "input_tokens": 435, "cache_creation_input_tokens": 30,
                "cache_read_input_tokens": 20, "output_tokens": 13
            })),
        ]);
        assert_eq!(
            u,
            Usage {
                input_tokens: Some(435),
                output_tokens: Some(13),
                cache_creation_tokens: Some(30),
                cache_read_tokens: Some(20),
            }
        );
    }

    #[test]
    fn message_delta_without_input_or_cache_counts_keeps_the_message_start_values() {
        let u = scanned(&[
            start_block(serde_json::json!({
                "input_tokens": 12, "cache_creation_input_tokens": 3, "cache_read_input_tokens": 5
            })),
            delta_block(serde_json::json!({"output_tokens": 4})),
            delta_block(serde_json::json!({"output_tokens": 9, "input_tokens": null})),
            delta_block(serde_json::json!({"output_tokens": 9, "input_tokens": -1})),
        ]);
        assert_eq!(
            u,
            Usage {
                input_tokens: Some(12),
                output_tokens: Some(9),
                cache_creation_tokens: Some(3),
                cache_read_tokens: Some(5),
            }
        );
    }

    #[test]
    fn message_delta_with_only_cache_counts_replaces_those_and_keeps_the_input() {
        let u = scanned(&[
            start_block(serde_json::json!({
                "input_tokens": 12, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
            })),
            delta_block(serde_json::json!({"cache_read_input_tokens": 40, "output_tokens": 2})),
        ]);
        assert_eq!(
            u,
            Usage {
                input_tokens: Some(12),
                output_tokens: Some(2),
                cache_creation_tokens: Some(0),
                cache_read_tokens: Some(40),
            }
        );
    }

    #[test]
    fn a_lower_message_delta_count_never_reduces_the_message_start_count() {
        // start non-zero + delta 0: each field keeps the start value
        let u = scanned(&[
            start_block(serde_json::json!({
                "input_tokens": 435, "cache_creation_input_tokens": 30, "cache_read_input_tokens": 20
            })),
            delta_block(serde_json::json!({
                "input_tokens": 0, "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0, "output_tokens": 13
            })),
        ]);
        assert_eq!(
            (u.input_tokens, u.cache_creation_tokens, u.cache_read_tokens),
            (Some(435), Some(30), Some(20))
        );
        // start non-zero + delta higher: each field takes the delta, independently
        for (field, want) in [
            ("input_tokens", (Some(500), Some(30), Some(20))),
            (
                "cache_creation_input_tokens",
                (Some(435), Some(500), Some(20)),
            ),
            ("cache_read_input_tokens", (Some(435), Some(30), Some(500))),
        ] {
            let mut d = serde_json::json!({"output_tokens": 13});
            d[field] = serde_json::json!(500);
            let u = scanned(&[
                start_block(serde_json::json!({
                    "input_tokens": 435, "cache_creation_input_tokens": 30, "cache_read_input_tokens": 20
                })),
                delta_block(d),
            ]);
            assert_eq!(
                (u.input_tokens, u.cache_creation_tokens, u.cache_read_tokens),
                want,
                "{field}"
            );
            // and a lower value in that field keeps the start value
            let mut d = serde_json::json!({"output_tokens": 13});
            d[field] = serde_json::json!(1);
            let u = scanned(&[
                start_block(serde_json::json!({
                    "input_tokens": 435, "cache_creation_input_tokens": 30, "cache_read_input_tokens": 20
                })),
                delta_block(d),
            ]);
            assert_eq!(
                (u.input_tokens, u.cache_creation_tokens, u.cache_read_tokens),
                (Some(435), Some(30), Some(20)),
                "{field}"
            );
        }
    }

    #[test]
    fn a_later_message_delta_without_an_output_count_keeps_the_earlier_output() {
        let u = scanned(&[
            start_block(serde_json::json!({"input_tokens": 0})),
            delta_block(serde_json::json!({"input_tokens": 435, "output_tokens": 13})),
            delta_block(serde_json::json!({"input_tokens": 435, "cache_read_input_tokens": 20})),
        ]);
        assert_eq!(
            (u.input_tokens, u.cache_read_tokens, u.output_tokens),
            (Some(435), Some(20), Some(13))
        );
    }

    #[test]
    fn a_larger_later_message_delta_input_count_wins() {
        let u = scanned(&[
            start_block(serde_json::json!({"input_tokens": 0})),
            delta_block(serde_json::json!({"input_tokens": 100, "output_tokens": 1})),
            delta_block(serde_json::json!({"input_tokens": 435, "output_tokens": 13})),
        ]);
        assert_eq!((u.input_tokens, u.output_tokens), (Some(435), Some(13)));
    }

    #[test]
    fn usage_from_message_json_reads_both_fields_and_ignores_anything_else() {
        assert_eq!(
            usage_from_message_json(br#"{"usage":{"input_tokens":7,"output_tokens":3}}"#),
            Usage {
                input_tokens: Some(7),
                output_tokens: Some(3),
                ..Default::default()
            }
        );
        assert_eq!(
            usage_from_message_json(br#"{"usage":{"input_tokens":7}}"#),
            Usage {
                input_tokens: Some(7),
                ..Default::default()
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
            run_scope: Default::default(),
            max_pre_auth: crate::gateway::permits::DEFAULT_MAX_PRE_AUTH,
            pools: crate::gateway::permits::PoolConfig::default(),
            allowed_models: vec!["m".into()],
            max_tokens_cap: 100,
            max_nested_calls_per_turn: 32,
            max_nested_calls_per_task: 256,
            max_depth: 3,
            identity_token_max_bytes: 4096,
            embeddings: None,
            chat: None,
            messages_server_tools: vec![],
            max_service_calls_per_minute: 3000,
        }
    }
    fn check(v: serde_json::Value) -> Result<ParsedRequest, Reason> {
        validate(&cfg(), v.to_string().as_bytes())
    }
    fn is_invalid(r: Result<ParsedRequest, Reason>) -> bool {
        matches!(r, Err(Reason::InvalidRequest(_)))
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

    fn with_tools(prefixes: &[&str]) -> GatewayConfig {
        GatewayConfig {
            messages_server_tools: prefixes.iter().map(|p| p.to_string()).collect(),
            ..cfg()
        }
    }
    fn tool_req(extra: &str) -> String {
        format!(r#"{{"model":"m","max_tokens":1,"messages":[]{extra}}}"#)
    }
    fn refused(cfg: &GatewayConfig, extra: &str, needle: &str) {
        match validate(cfg, tool_req(extra).as_bytes()) {
            Err(Reason::InvalidRequest(m)) => {
                assert!(m.contains(needle), "{extra}: {m}")
            }
            other => panic!("{extra}: expected a refusal, got {:?}", other.err()),
        }
    }
    fn allowed(cfg: &GatewayConfig, extra: &str) {
        assert!(validate(cfg, tool_req(extra).as_bytes()).is_ok(), "{extra}");
    }

    #[test]
    fn server_and_typed_tools_are_refused_by_default() {
        let c = cfg();
        for ty in [
            "web_search_20250305",
            "web_fetch_20250910",
            "code_execution_20250522",
            "bash_20250124",
            "text_editor_20250124",
            "computer_20250124",
            "memory_20250818",
            "Custom",
            "custom ",
        ] {
            refused(
                &c,
                &format!(r#","tools":[{{"type":"{ty}","name":"x"}}]"#),
                "not allowed",
            );
        }
        allowed(&c, r#","tools":[{"name":"t","input_schema":{}}]"#);
        allowed(&c, r#","tools":[{"type":"custom","name":"t"}]"#);
        allowed(&c, r#","tools":[]"#);
        allowed(&c, "");
        // a refusal in a later entry still refuses
        refused(
            &c,
            r#","tools":[{"name":"t"},{"type":"web_search_20250305"}]"#,
            "not allowed",
        );
    }

    #[test]
    fn mcp_servers_is_refused_under_any_case_fold() {
        let c = with_tools(&["web_search_"]);
        for k in ["mcp_servers", "MCP_SERVERS", "Mcp_Servers"] {
            refused(&c, &format!(r#","{k}":[]"#), "mcp_servers");
        }
        refused(&c, r#","mcp_servers":null"#, "mcp_servers");
    }

    #[test]
    fn folded_mcp_servers_and_a_padded_custom_are_refused() {
        let c = cfg();
        refused(&c, ",\"mcp_\u{17F}ervers\":[]", "mcp_servers");
        refused(
            &c,
            r#","tools":[{"type":" custom","name":"x"}]"#,
            "not allowed",
        );
        refused(
            &c,
            r#","tools":[{"type":"custom ","name":"x"}]"#,
            "not allowed",
        );
    }

    #[test]
    fn the_tool_key_scan_fails_closed_on_a_parse_error() {
        use crate::gateway::wire::{tool_key_violation, MessagesKeyViolation};
        for chat in [false, true] {
            assert_eq!(
                tool_key_violation(b"{\"tools\":[", chat),
                Some(MessagesKeyViolation::Malformed)
            );
            assert_eq!(
                tool_key_violation(b"[]", chat),
                Some(MessagesKeyViolation::Malformed)
            );
        }
    }

    #[test]
    fn a_tools_key_that_folds_to_tools_must_be_exactly_tools() {
        let c = cfg();
        refused(
            &c,
            r#","TOOLS":[{"type":"web_search_20250305"}]"#,
            "exactly `tools`",
        );
        refused(&c, r#","Tools":[]"#, "exactly `tools`");
        // the long s folds to s, the Kelvin sign to k
        refused(&c, ",\"tool\u{17F}\":[]", "exactly `tools`");
    }

    #[test]
    fn tools_must_be_an_array_of_objects() {
        let c = cfg();
        for t in [
            r#"{}"#,
            r#""x""#,
            "1",
            "null",
            "true",
            r#"[1]"#,
            r#"[null]"#,
            r#"[[]]"#,
            r#"["web_search"]"#,
        ] {
            refused(&c, &format!(r#","tools":{t}"#), "array of objects");
        }
    }

    #[test]
    fn type_must_be_a_non_empty_string() {
        let c = with_tools(&[""]);
        for t in ["1", "null", "true", "[]", r#"{"a":1}"#, r#""""#] {
            refused(
                &c,
                &format!(r#","tools":[{{"type":{t}}}]"#),
                "non-empty string",
            );
        }
    }

    #[test]
    fn duplicate_and_case_folded_keys_inside_a_tool_are_refused() {
        let c = with_tools(&["web_search_"]);
        refused(
            &c,
            r#","tools":[{"type":"custom","type":"web_search_20250305"}]"#,
            "duplicate keys in a tools entry",
        );
        refused(
            &c,
            r#","tools":[{"type":"custom","name":"a","name":"b"}]"#,
            "duplicate keys in a tools entry",
        );
        refused(
            &c,
            r#","tools":[{"type":"custom","NAME":"b","name":"a"}]"#,
            "duplicate keys in a tools entry",
        );
        // a duplicate in the second entry, and a Kelvin-sign fold of an ordinary key
        refused(
            &c,
            r#","tools":[{"name":"a"},{"name":"a","name":"b"}]"#,
            "duplicate keys in a tools entry",
        );
        refused(
            &c,
            ",\"tools\":[{\"mk\":1,\"m\u{212A}\":2}]",
            "duplicate keys in a tools entry",
        );
        allowed(&c, r#","tools":[{"name":"a"},{"name":"a"}]"#);
    }

    #[test]
    fn a_type_key_spelled_any_other_way_is_refused() {
        let c = with_tools(&["web_search_"]);
        for k in ["TYPE", "Type", "tYpe"] {
            refused(
                &c,
                &format!(r#","tools":[{{"{k}":"web_search_20250305","name":"x"}}]"#),
                "exactly `type`",
            );
        }
    }

    #[test]
    fn allow_list_prefixes_are_case_sensitive_and_match_only_a_prefix() {
        let c = with_tools(&["web_search_", "bash_"]);
        allowed(
            &c,
            r#","tools":[{"type":"web_search_20250305","name":"web_search"}]"#,
        );
        allowed(
            &c,
            r#","tools":[{"type":"bash_20250124","name":"bash"},{"type":"custom"},{"name":"t"}]"#,
        );
        refused(
            &c,
            r#","tools":[{"type":"WEB_SEARCH_20250305"}]"#,
            "not allowed",
        );
        refused(
            &c,
            r#","tools":[{"type":"Web_search_20250305"}]"#,
            "not allowed",
        );
        refused(
            &c,
            r#","tools":[{"type":"x_web_search_20250305"}]"#,
            "not allowed",
        );
        refused(
            &c,
            r#","tools":[{"type":"web_fetch_20250910"}]"#,
            "not allowed",
        );
        refused(&c, r#","tools":[{"type":"web_search"}]"#, "not allowed");
        // an allow-list never lifts the mcp_servers refusal
        refused(&c, r#","mcp_servers":[]"#, "mcp_servers");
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

    #[tokio::test]
    async fn messages_operation_declares_its_wire_contract() {
        use super::super::operation::Operation;
        assert_eq!(Messages::NAME, "messages");
        assert!(matches!(Messages::target(), Target::Llm));
        assert_eq!(Messages::quota_kind(), QuotaKind::LlmCall);
        assert_eq!(Messages::OVERSIZE, Reason::UpstreamTransport);
        // The ONLY caller-derived upstream header is anthropic-version (default when absent).
        let none = Messages::forward_headers(&HeaderMap::new());
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].0.as_str(), "anthropic-version");
        assert_eq!(none[0].1, "2023-06-01");
        let mut h = HeaderMap::new();
        h.insert("anthropic-version", "2024-01-01".parse().unwrap());
        h.insert("x-api-key", "k".parse().unwrap());
        h.insert("anthropic-beta", "b".parse().unwrap());
        h.insert("authorization", "Bearer b".parse().unwrap());
        let some = Messages::forward_headers(&h);
        assert_eq!(some.len(), 1, "no other caller header is derived: {some:?}");
        assert_eq!(some[0].1, "2024-01-01");
        // The route and the buffered cap are pinned too (they need a state; a lazy pool never connects).
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .unwrap();
        let state = GatewayState::try_new(
            pool.clone(),
            std::sync::Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(kubeclaw_broker::KeyRing::generate("k1")),
            std::sync::Arc::new(crate::turn::live::LiveTurns::default()),
            cfg(),
            "http://b",
        )
        .unwrap();
        assert_eq!(
            Messages::route(&state).unwrap(),
            UpstreamRoute::new("anthropic", "/v1/messages")
        );
        assert_eq!(Messages::max_response_bytes(&state), 8 * 1024 * 1024);
        let state =
            state.with_messages_route(UpstreamRoute::new("compat", "/anthropic/v1/messages"));
        assert_eq!(
            Messages::route(&state).unwrap(),
            UpstreamRoute::new("compat", "/anthropic/v1/messages")
        );
    }

    #[test]
    fn the_reserve_estimate_is_the_body_over_four_plus_max_tokens() {
        let body = br#"{"model":"m","max_tokens":10,"messages":[]}"#;
        let p = validate(&cfg(), body).unwrap();
        let e = <Messages as Operation>::reserve_estimate(&p, 401);
        assert_eq!((e.input_tokens, e.output_tokens), (101, 10));
    }
}

//! `POST /v1/chat/completions` (docs/specs/2026-10-05-v2-gateway-chat.md §3): an OpenAI-compatible
//! chat call under the gateway's usual intersection, budget, quota and audit. The body is
//! forwarded VERBATIM; this module only validates it (§3.2), names its upstream and quota kind,
//! and reads usage for the log line (buffered JSON and OpenAI SSE framing, §3.4). Everything else
//! is the shared pipeline in `operation.rs`.
use super::error::{ErrorShape, Reason};
use super::operation::{Operation, RequestLog};
use super::wire::{
    self, bad, has_duplicate_top_level_key, other_scalars, top_level_usage, Scalar, Skip, Walked,
};
use super::{GatewayConfig, GatewayState, Target, UpstreamConfig};
use crate::llm::upstream::UpstreamRoute;
use crate::quota::QuotaKind;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde::de::{Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// OpenAI echoes its request id as `x-request-id`.
const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

pub(crate) struct ParsedChat {
    pub model: String,
    pub stream: bool,
    /// A streamed call's body with `stream_options.include_usage = true` (the gateway always asks, so metering never depends on
    /// the caller). `None` for a buffered call (forwarded verbatim).
    pub upstream_body: Option<bytes::Bytes>,
    /// The caller itself asked for the usage chunk; when not, the gateway drops it from the stream it relays.
    pub caller_wants_usage: bool,
    /// The larger of `max_completion_tokens` and `max_tokens` (whichever are present): the most output the call can produce (D11's reservation).
    pub max_output: u64,
}

/// `body` with `stream_options.include_usage = true` merged in (other options kept), and whether the caller already had it `true`.
/// `None` when the body cannot be re-encoded (it then goes verbatim: the call is merely unmeasured).
fn with_include_usage(body: &[u8]) -> Option<(bytes::Bytes, bool)> {
    let mut v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = v.as_object_mut()?;
    let opts = obj
        .entry("stream_options")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()?;
    let asked = opts.get("include_usage") == Some(&serde_json::Value::Bool(true));
    opts.insert("include_usage".into(), serde_json::Value::Bool(true));
    Some((bytes::Bytes::from(serde_json::to_vec(&v).ok()?), asked))
}

/// The `data` of one SSE event block: its `data:` lines joined with `\n` (SSE's rule), lines ending in `\r\n`, `\n` or `\r`.
fn sse_data(block: &str) -> Option<String> {
    let norm = block.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = norm
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .peekable();
    lines.peek()?;
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// An SSE event block that is the trailing usage-only chunk: `choices` empty and a `usage` object.
fn is_usage_only_chunk(block: &str) -> bool {
    let Some(data) = sse_data(block) else {
        return false;
    };
    if !data.contains("usage") {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
        return false;
    };
    v.get("choices")
        .and_then(|c| c.as_array())
        .is_some_and(Vec::is_empty)
        && v.get("usage").is_some_and(serde_json::Value::is_object)
}

pub(crate) use super::wire::Usage;

const MESSAGES_MSG: &str = "invalid_request_error: messages must be a non-empty array of objects";
const TOKENS_REQUIRED_MSG: &str =
    "invalid_request_error: max_tokens or max_completion_tokens is required";
const MAX_TOKENS_MSG: &str = "invalid_request_error: max_tokens must be a non-negative integer";
const MAX_COMPLETION_MSG: &str =
    "invalid_request_error: max_completion_tokens must be a non-negative integer";
const CAP_MSG: &str =
    "invalid_request_error: max_tokens and max_completion_tokens must not exceed the gateway cap";

/// The shape of `messages`: how many items, and whether every one is an object. Nothing about an
/// item's content is recorded (R11).
enum MessagesShape {
    Arr { len: usize, all_objects: bool },
    Other,
}
struct MessagesV;
impl<'de> Visitor<'de> for MessagesV {
    type Value = MessagesShape;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(MessagesShape, MessagesShape::Other);
    fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<MessagesShape, A::Error> {
        wire::drain_map(a).map(|()| MessagesShape::Other)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<MessagesShape, A::Error> {
        let (mut len, mut all_objects) = (0usize, true);
        while let Some(item) = a.next_element::<Scalar>()? {
            len += 1;
            all_objects &= matches!(item, Scalar::Obj);
        }
        Ok(MessagesShape::Arr { len, all_objects })
    }
}
impl<'de> Deserialize<'de> for MessagesShape {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(MessagesV)
    }
}

/// Typed, streaming validation (G4 risk 161): one walk records only the SHAPE of the fields the
/// gateway checks; no `Value` tree, no per-element allocation. Unknown fields are skipped
/// under the shared 128-deep recursion limit.
#[derive(Default)]
struct Fields {
    model: Option<Scalar>,
    messages: Option<MessagesShape>,
    max_tokens: Option<Scalar>,
    max_completion_tokens: Option<Scalar>,
    n: Option<Scalar>,
    stream: Option<Scalar>,
    stream_options: Option<Scalar>,
}
struct FieldsV<'a>(&'a mut Fields);
impl<'de> Visitor<'de> for FieldsV<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<(), A::Error> {
        while let Some(k) = m.next_key::<String>()? {
            match k.as_str() {
                "model" => self.0.model = Some(m.next_value()?),
                "messages" => self.0.messages = Some(m.next_value()?),
                "max_tokens" => self.0.max_tokens = Some(m.next_value()?),
                "max_completion_tokens" => self.0.max_completion_tokens = Some(m.next_value()?),
                "n" => self.0.n = Some(m.next_value()?),
                "stream" => self.0.stream = Some(m.next_value()?),
                "stream_options" => self.0.stream_options = Some(m.next_value()?),
                _ => {
                    m.next_value::<Skip>()?;
                }
            }
        }
        Ok(())
    }
}
impl<'de> DeserializeSeed<'de> for &mut Fields {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(FieldsV(self))
    }
}

/// Spec §3.2, in the table's order; all in memory (pipeline step 3a). `null` for any checked
/// field is "present and wrong type", never "absent".
pub(crate) fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedChat, Reason> {
    let mut f = Fields::default();
    match wire::walk(body, &mut f, None) {
        // `Aborted` cannot happen (no sentinel is passed); refuse rather than guess.
        Walked::NotJson | Walked::Aborted => {
            return Err(bad("invalid_request_error: body is not valid JSON"))
        }
        Walked::NotObject => return Err(bad("invalid_request_error: body must be a JSON object")),
        Walked::Done => {}
    }
    if has_duplicate_top_level_key(body) {
        return Err(bad(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let model = UpstreamConfig::require_model(&config.chat, f.model.as_ref())?.to_string();
    match &f.messages {
        Some(MessagesShape::Arr { len, all_objects }) if *len > 0 && *all_objects => {}
        _ => return Err(bad(MESSAGES_MSG)),
    }
    if f.max_tokens.is_none() && f.max_completion_tokens.is_none() {
        return Err(bad(TOKENS_REQUIRED_MSG));
    }
    // Types first (naming the offending field), then ONE cap check over every present value.
    let mut bounds: [Option<u64>; 2] = [None, None];
    for (slot, (field, msg)) in [
        (&f.max_tokens, MAX_TOKENS_MSG),
        (&f.max_completion_tokens, MAX_COMPLETION_MSG),
    ]
    .into_iter()
    .enumerate()
    {
        match field {
            None => {}
            Some(Scalar::U64(n)) => bounds[slot] = Some(*n),
            Some(_) => return Err(bad(msg)),
        }
    }
    if bounds.iter().flatten().any(|n| *n > config.max_tokens_cap) {
        return Err(bad(CAP_MSG));
    }
    if f.n.as_ref().is_some_and(|n| !matches!(n, Scalar::U64(1))) {
        return Err(bad("invalid_request_error: n must be 1"));
    }
    let stream = match &f.stream {
        None => false,
        Some(Scalar::Bool(b)) => *b,
        Some(_) => return Err(bad("invalid_request_error: stream must be a boolean")),
    };
    if f.stream_options
        .as_ref()
        .is_some_and(|o| !matches!(o, Scalar::Obj))
    {
        return Err(bad(
            "invalid_request_error: stream_options must be an object",
        ));
    }
    wire::check_tool_policy(body, &config.messages_server_tools, true)?;
    let rewritten = if stream {
        with_include_usage(body)
    } else {
        None
    };
    let max_output = bounds[0].max(bounds[1]).unwrap_or(0);
    Ok(ParsedChat {
        max_output,
        model,
        stream,
        caller_wants_usage: rewritten.as_ref().is_some_and(|(_, asked)| *asked),
        upstream_body: rewritten.map(|(b, _)| b),
    })
}

/// Usage out of a buffered 2xx body; typed, never panics, absent or ill-typed => omitted.
pub(crate) fn usage_from_chat_json(body: &[u8]) -> Usage {
    top_level_usage(body).unwrap_or_default()
}

/// Usage out of one OpenAI SSE event block (spec §3.4); LOG LINE only.
pub(crate) fn scan_sse_block(block: &str, usage: &mut Usage) {
    let Some(data) = sse_data(block) else {
        return;
    };
    let data = data.trim();
    if data == "[DONE]" {
        return;
    }
    // A chunk whose usage carries no well-typed count never erases a good earlier value.
    if let Some(u) = top_level_usage(data.as_bytes()).filter(Usage::any) {
        *usage = u;
    }
}

/// `POST /v1/chat/completions` as a gateway operation (spec §4).
pub(crate) struct Chat;

impl Operation for Chat {
    type Parsed = ParsedChat;
    type Usage = Usage;
    const NAME: &'static str = "chat";
    const ERROR_SHAPE: ErrorShape = ErrorShape::OpenAi;
    const REQUEST_ID_HEADER: HeaderName = REQUEST_ID;
    const OVERSIZE: Reason = Reason::UpstreamResponseTooLarge;

    fn target() -> Target {
        Target::Chat
    }
    fn quota_kind() -> QuotaKind {
        QuotaKind::LlmCall
    }
    fn route(state: &GatewayState) -> Result<UpstreamRoute, Reason> {
        UpstreamConfig::route(&state.config.chat)
    }
    fn max_response_bytes(state: &GatewayState) -> usize {
        UpstreamConfig::response_cap(&state.config.chat)
    }
    fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedChat, Reason> {
        validate(config, body)
    }
    fn model(parsed: &ParsedChat) -> &str {
        &parsed.model
    }
    fn wants_stream(parsed: &ParsedChat) -> bool {
        parsed.stream
    }
    fn forward_headers(_caller: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
        // Nothing the caller sent -- in particular never its Authorization -- travels upstream.
        Vec::new()
    }
    fn usage_from_body(body: &[u8]) -> Usage {
        usage_from_chat_json(body)
    }
    fn upstream_body(parsed: &ParsedChat, body: bytes::Bytes) -> bytes::Bytes {
        parsed.upstream_body.clone().unwrap_or(body)
    }
    fn strips_usage_events(parsed: &ParsedChat) -> bool {
        // Only when the gateway's own rewrite is what asked for the chunk.
        parsed.upstream_body.is_some() && !parsed.caller_wants_usage
    }
    fn is_usage_only_event(block: &str) -> bool {
        is_usage_only_chunk(block)
    }
    fn scan_sse_block(block: &str, usage: &mut Usage) {
        scan_sse_block(block, usage)
    }
    fn measured(usage: &Usage, model: &str) -> Option<crate::usage::Measured> {
        // `prompt_tokens` is the whole prompt (uncached input); a call with neither count carries no usable usage.
        if usage.prompt_tokens.is_none() && usage.completion_tokens.is_none() {
            return None;
        }
        let sat = |n: Option<u64>| u32::try_from(n.unwrap_or(0)).unwrap_or(u32::MAX);
        // Cached prompt tokens are split out exactly like the coordinator's own Chat Completions decoder (`llm/openai_chat.rs`).
        let prompt = sat(usage.prompt_tokens);
        let cached = sat(usage.cached_tokens).min(prompt);
        Some(crate::usage::Measured {
            model: model.to_string(),
            split: crate::usage::Split {
                uncached_input: prompt - cached,
                cache_creation: 0,
                cache_read: cached,
                output: sat(usage.completion_tokens),
            },
        })
    }
    fn reserve_estimate(parsed: &ParsedChat, body_len: usize) -> crate::usage::Estimate {
        crate::usage::Estimate::of_body(body_len, parsed.max_output)
    }
    fn log_completed(log: &RequestLog, usage: Usage) {
        // `Option<u64>` records nothing when `None`: absent usage is omitted, never 0.
        tracing::info!(
            target: "gateway.chat",
            sub = %log.sub, via = %log.via, mode = %log.mode, model = %log.model,
            status = log.status, request_id = log.request_id.as_deref().map(tracing::field::display),
            prompt_tokens = usage.prompt_tokens, completion_tokens = usage.completion_tokens,
            total_tokens = usage.total_tokens,
            "gateway chat request completed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::ChatConfig;

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            run_scope: Default::default(),
            max_pre_auth: crate::gateway::permits::DEFAULT_MAX_PRE_AUTH,
            pools: crate::gateway::permits::PoolConfig::default(),
            messages_server_tools: vec![],
            max_service_calls_per_minute: 3000,
            allowed_models: vec![],
            max_tokens_cap: 100,
            max_nested_calls_per_turn: 1,
            max_nested_calls_per_task: 256,
            max_depth: 1,
            identity_token_max_bytes: 4096,
            embeddings: None,
            chat: Some(ChatConfig {
                upstream: "chat".into(),
                path: "/v1/chat/completions".into(),
                models: vec!["m".into(), "m-2".into()],
                max_response_bytes: 1024,
            }),
        }
    }
    fn v(body: serde_json::Value) -> Result<ParsedChat, Reason> {
        validate(&cfg(), body.to_string().as_bytes())
    }
    fn is_invalid(r: Result<ParsedChat, Reason>) -> bool {
        matches!(r, Err(Reason::InvalidRequest(_)))
    }
    fn msg_of(r: Result<ParsedChat, Reason>) -> &'static str {
        match r {
            Err(Reason::InvalidRequest(m)) => m,
            other => panic!(
                "expected an invalid_request refusal, got {:?}",
                other.map(|p| p.model)
            ),
        }
    }
    fn ok_body() -> serde_json::Value {
        serde_json::json!({"model": "m", "max_tokens": 5, "messages": [{"role": "user", "content": "x"}]})
    }
    fn with(k: &str, val: serde_json::Value) -> Result<ParsedChat, Reason> {
        let mut b = ok_body();
        b[k] = val;
        v(b)
    }

    #[test]
    fn a_minimal_request_is_accepted_and_reports_model_and_stream() {
        let p = v(ok_body()).unwrap();
        assert_eq!((p.model.as_str(), p.stream), ("m", false));
        let p = with("stream", serde_json::json!(true)).unwrap();
        assert!(p.stream);
        assert!(!with("stream", serde_json::json!(false)).unwrap().stream);
    }

    /// Spec §3.2, the `messages` row.
    #[test]
    fn messages_must_be_a_non_empty_array_of_objects() {
        for ok in [
            serde_json::json!([{}]),
            serde_json::json!([{"role": "user", "content": "x"}, {"role": "assistant", "content": null}]),
            serde_json::json!([{"role": "user", "content": [{"type": "text", "text": "a"}]}]),
        ] {
            assert!(with("messages", ok.clone()).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!("x"),
            serde_json::json!(5),
            serde_json::json!(null),
            serde_json::json!(["x"]),
            serde_json::json!([null]),
            serde_json::json!([[]]),
            serde_json::json!([{}, "x"]),
        ] {
            assert_eq!(
                msg_of(with("messages", bad.clone())),
                "invalid_request_error: messages must be a non-empty array of objects",
                "{bad}"
            );
        }
        let mut b = ok_body();
        b.as_object_mut().unwrap().remove("messages");
        assert!(is_invalid(v(b)), "messages is required");
        // 100 000 small messages (~3 MB, inside the 4 MiB body cap) validate with no Value tree
        let big = format!(
            r#"{{"model":"m","max_tokens":1,"messages":[{}]}}"#,
            vec![r#"{"role":"user","content":"x"}"#; 100_000].join(",")
        );
        assert!(validate(&cfg(), big.as_bytes()).is_ok());
    }

    /// Spec §3.2: exact model match, in the table's order, before any other field is judged.
    #[test]
    fn the_model_must_match_exactly_and_is_checked_first() {
        assert!(v(serde_json::json!({"model": "m-2", "max_tokens": 1, "messages": [{}]})).is_ok());
        for bad in ["M", " m", "m ", "m\n", "m-3", "", "m\u{0}"] {
            assert_eq!(
                with("model", serde_json::json!(bad)).err(),
                Some(Reason::ModelNotAllowed),
                "{bad:?}"
            );
        }
        for not_string in [
            serde_json::json!(5),
            serde_json::json!(null),
            serde_json::json!(["m"]),
        ] {
            assert_eq!(
                msg_of(with("model", not_string)),
                "invalid_request_error: model must be a string"
            );
        }
        let mut b = ok_body();
        b.as_object_mut().unwrap().remove("model");
        assert!(is_invalid(v(b)), "absent model");
        // a bad model beats a bad everything-else (table order)
        assert_eq!(
            v(serde_json::json!({"model": "nope", "messages": 5, "n": 9, "stream": "x"})).err(),
            Some(Reason::ModelNotAllowed)
        );
    }

    /// Spec §3.2 / R2: at least one token field, every present one a non-negative integer, every
    /// present one within the cap. Mutation 3 (only `max_tokens` is capped) must make this fail.
    #[test]
    fn the_token_bound_is_required_and_every_present_field_is_capped() {
        let body = |fields: serde_json::Value| {
            let mut b = serde_json::json!({"model": "m", "messages": [{}]});
            for (k, val) in fields.as_object().unwrap() {
                b[k] = val.clone();
            }
            v(b)
        };
        let required = "invalid_request_error: max_tokens or max_completion_tokens is required";
        assert_eq!(msg_of(body(serde_json::json!({}))), required);
        // each field alone, at the cap and at 0
        for f in ["max_tokens", "max_completion_tokens"] {
            for ok in [0u64, 1, 100] {
                assert!(body(serde_json::json!({ f: ok })).is_ok(), "{f}={ok}");
            }
            assert_eq!(
                msg_of(body(serde_json::json!({ f: 101 }))),
                "invalid_request_error: max_tokens and max_completion_tokens must not exceed the gateway cap",
                "{f}=101"
            );
        }
        // BOTH present: each is bounded (the upstream may honour either)
        assert!(body(serde_json::json!({"max_tokens": 1, "max_completion_tokens": 100})).is_ok());
        assert!(body(serde_json::json!({"max_tokens": 100, "max_completion_tokens": 1})).is_ok());
        for (a, b) in [(1u64, 101u64), (101, 1), (101, 101)] {
            assert!(
                is_invalid(body(
                    serde_json::json!({"max_tokens": a, "max_completion_tokens": b})
                )),
                "{a}/{b}"
            );
        }
        // wrong types name the offending field; null is "present and wrong", never "absent"
        for bad in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("5"),
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!([5]),
            serde_json::json!({"a": 1}),
        ] {
            assert_eq!(
                msg_of(body(serde_json::json!({"max_tokens": bad}))),
                "invalid_request_error: max_tokens must be a non-negative integer",
                "{bad}"
            );
            assert_eq!(
                msg_of(body(serde_json::json!({"max_completion_tokens": bad}))),
                "invalid_request_error: max_completion_tokens must be a non-negative integer",
                "{bad}"
            );
        }
        // a null beside a valid one is still refused (fail closed, no fallback to the other)
        assert!(is_invalid(body(
            serde_json::json!({"max_tokens": null, "max_completion_tokens": 5})
        )));
        // a type error is reported before a cap error (table order)
        assert_eq!(
            msg_of(body(
                serde_json::json!({"max_tokens": 999, "max_completion_tokens": "x"})
            )),
            "invalid_request_error: max_completion_tokens must be a non-negative integer"
        );
    }

    /// Spec §3.2 / R3, R4. Mutation 4 (any integer `n`) must make this fail.
    #[test]
    fn n_is_one_stream_is_a_boolean_and_stream_options_an_object() {
        assert!(with("n", serde_json::json!(1)).is_ok());
        for bad in [
            serde_json::json!(0),
            serde_json::json!(2),
            serde_json::json!(128),
            serde_json::json!("1"),
            serde_json::json!(1.0),
            serde_json::json!(-1),
            serde_json::json!(null),
            serde_json::json!([1]),
        ] {
            assert_eq!(
                msg_of(with("n", bad.clone())),
                "invalid_request_error: n must be 1",
                "{bad}"
            );
        }
        for bad in [
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::json!(0),
            serde_json::json!(null),
            serde_json::json!({}),
        ] {
            assert_eq!(
                msg_of(with("stream", bad.clone())),
                "invalid_request_error: stream must be a boolean",
                "{bad}"
            );
        }
        for ok in [
            serde_json::json!({}),
            serde_json::json!({"include_usage": true}),
        ] {
            assert!(with("stream_options", ok).is_ok());
        }
        for bad in [
            serde_json::json!([]),
            serde_json::json!("x"),
            serde_json::json!(true),
            serde_json::json!(null),
        ] {
            assert_eq!(
                msg_of(with("stream_options", bad.clone())),
                "invalid_request_error: stream_options must be an object",
                "{bad}"
            );
        }
        // stream is judged before stream_options (table order)
        let mut b = ok_body();
        b["stream"] = serde_json::json!("x");
        b["stream_options"] = serde_json::json!(1);
        assert_eq!(
            msg_of(v(b)),
            "invalid_request_error: stream must be a boolean"
        );
    }

    /// Parser differential. Mutation 12 (drop the guard) must make this fail.
    #[test]
    fn duplicate_top_level_keys_are_refused_and_malformed_bodies_classified() {
        for raw in [
            &br#"{"model":"m","max_tokens":1,"messages":[{}],"model":"evil"}"#[..],
            br#"{"model":"evil","max_tokens":1,"messages":[{}],"model":"m"}"#,
            br#"{"model":"m","max_tokens":1,"max_tokens":9999,"messages":[{}]}"#,
            br#"{"model":"m","max_completion_tokens":1,"max_completion_tokens":9999,"messages":[{}]}"#,
            br#"{"model":"m","max_tokens":1,"messages":[{}],"n":1,"n":5}"#,
        ] {
            assert_eq!(
                msg_of(validate(&cfg(), raw)),
                "invalid_request_error: duplicate keys in the request body",
                "{}",
                String::from_utf8_lossy(raw)
            );
        }
        // nested repeats are never inspected (only the top level decides what the gateway checks)
        assert!(validate(
            &cfg(),
            br#"{"model":"m","max_tokens":1,"messages":[{"a":1,"a":2}],"extra":{"k":1,"k":2}}"#
        )
        .is_ok());
        let not_json = "invalid_request_error: body is not valid JSON";
        assert_eq!(msg_of(validate(&cfg(), b"{nope")), not_json);
        assert_eq!(msg_of(validate(&cfg(), b"[1,")), not_json);
        assert_eq!(msg_of(validate(&cfg(), b"")), not_json);
        assert_eq!(
            msg_of(validate(&cfg(), b"[1]")),
            "invalid_request_error: body must be a JSON object"
        );
        assert_eq!(
            msg_of(validate(&cfg(), b"5")),
            "invalid_request_error: body must be a JSON object"
        );
        assert_eq!(
            msg_of(validate(&cfg(), b"{\"model\":\"m\",\"x\":\"\xff\xfe\"}")),
            not_json,
            "non-UTF-8 is not JSON"
        );
        let deep = format!(
            r#"{{"model":"m","max_tokens":1,"messages":[{{}}],"x":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(
            msg_of(validate(&cfg(), deep.as_bytes())),
            not_json,
            "over-deep is not JSON"
        );
    }

    #[test]
    fn unknown_fields_pass_through_unvalidated() {
        let mut b = ok_body();
        for (k, val) in [
            (
                "tools",
                serde_json::json!([{"type": "function", "function": {"name": "f", "parameters": {"a": [1, {"b": null}]}}}]),
            ),
            ("tool_choice", serde_json::json!("auto")),
            (
                "response_format",
                serde_json::json!({"type": "json_object"}),
            ),
            ("logprobs", serde_json::json!(true)),
            ("store", serde_json::json!(true)),
            ("user", serde_json::json!(5)),
            ("x_anything", serde_json::json!({"a": [1, 2]})),
        ] {
            b[k] = val;
        }
        assert!(v(b).is_ok(), "R12: not inspected");
    }

    fn tools_cfg(prefixes: &[&str]) -> GatewayConfig {
        GatewayConfig {
            messages_server_tools: prefixes.iter().map(|p| p.to_string()).collect(),
            ..cfg()
        }
    }
    fn chat_raw(extra: &str) -> String {
        format!(
            r#"{{"model":"m","max_tokens":5,"messages":[{{"role":"user","content":"x"}}]{extra}}}"#
        )
    }
    fn chat_refused(c: &GatewayConfig, extra: &str, needle: &str) {
        match validate(c, chat_raw(extra).as_bytes()) {
            Err(Reason::InvalidRequest(m)) => assert!(m.contains(needle), "{extra}: {m}"),
            other => panic!("{extra}: expected a refusal, got {:?}", other.err()),
        }
    }
    fn chat_ok(c: &GatewayConfig, extra: &str) {
        assert!(validate(c, chat_raw(extra).as_bytes()).is_ok(), "{extra}");
    }

    #[test]
    fn chat_tools_are_function_only_unless_a_prefix_is_allow_listed() {
        let c = cfg();
        chat_ok(
            &c,
            r#","tools":[{"type":"function","function":{"name":"f"}}]"#,
        );
        chat_ok(&c, r#","tools":[]"#);
        chat_ok(&c, "");
        for ty in [
            "web_search_preview",
            "custom",
            "Function",
            "function ",
            "mcp",
            "bash_20250124",
        ] {
            chat_refused(
                &c,
                &format!(r#","tools":[{{"type":"{ty}"}}]"#),
                "not allowed",
            );
        }
        chat_refused(
            &c,
            r#","tools":[{"function":{"name":"f"}}]"#,
            "non-empty string",
        );
        chat_refused(&c, r#","tools":[{"type":""}]"#, "non-empty string");
        chat_refused(&c, r#","tools":[{"type":1}]"#, "non-empty string");
        let p = tools_cfg(&["mcp"]);
        chat_ok(&p, r#","tools":[{"type":"function"},{"type":"mcp"}]"#);
        chat_refused(&p, r#","tools":[{"type":"MCP"}]"#, "not allowed");
    }

    #[test]
    fn chat_tools_shape_and_key_rules() {
        let c = tools_cfg(&["mcp"]);
        for t in ["{}", r#""x""#, "1", "null", "[1]", "[null]", "[[]]"] {
            chat_refused(&c, &format!(r#","tools":{t}"#), "array of objects");
        }
        chat_refused(&c, r#","TOOLS":[]"#, "exactly `tools`");
        chat_refused(&c, ",\"tool\u{17F}\":[]", "exactly `tools`");
        chat_refused(
            &c,
            r#","tools":[{"type":"function","type":"mcp"}]"#,
            "duplicate keys in a tools entry",
        );
        chat_refused(
            &c,
            r#","tools":[{"type":"function","FUNCTION":1,"function":{}}]"#,
            "duplicate keys in a tools entry",
        );
        chat_refused(&c, r#","tools":[{"TYPE":"mcp"}]"#, "exactly `type`");
        // the mcp_servers refusal is a /v1/messages rule, not a chat one
        chat_ok(&c, r#","mcp_servers":[]"#);
    }

    #[test]
    fn chat_web_search_options_needs_the_web_search_prefix() {
        let c = cfg();
        chat_refused(&c, r#","web_search_options":{}"#, "web_search_options");
        chat_refused(&c, r#","WEB_SEARCH_OPTIONS":{}"#, "web_search_options");
        chat_refused(
            &tools_cfg(&["bash_"]),
            r#","web_search_options":{}"#,
            "web_search_options",
        );
        let p = tools_cfg(&["web_search"]);
        chat_ok(&p, r#","web_search_options":{}"#);
        chat_ok(&p, r#","WEB_SEARCH_OPTIONS":{}"#);
    }

    #[test]
    fn web_search_options_never_masks_another_violation_whatever_the_key_order() {
        let p = tools_cfg(&["web_search", "mcp"]);
        let wso = r#""web_search_options":{}"#;
        for bad in [
            r#""TOOLS":[{"type":"function"}]"#,
            r#""tools":[{"type":"bash_20250124"}]"#,
            r#""tools":[{"type":"mcp","type":"function"}]"#,
            r#""tools":[{"TYPE":"mcp"}]"#,
            r#""tools":{}"#,
        ] {
            chat_refused(&p, &format!(",{wso},{bad}"), "invalid_request_error");
            chat_refused(&p, &format!(",{bad},{wso}"), "invalid_request_error");
            chat_refused(
                &p,
                &format!(",{wso},{bad},\"WEB_SEARCH_OPTIONS\":1"),
                "keys",
            );
        }
        chat_ok(&p, &format!(",{wso},\"tools\":[{{\"type\":\"mcp\"}}]"));
        // not allow-listed: the options key itself is the refusal, in either order
        chat_refused(
            &cfg(),
            &format!(",{wso},\"tools\":[]"),
            "web_search_options",
        );
    }

    #[test]
    fn a_configless_gateway_never_validates() {
        let mut c = cfg();
        c.chat = None;
        assert_eq!(
            validate(&c, ok_body().to_string().as_bytes()).err(),
            Some(Reason::OperationNotConfigured),
            "fail closed, never an unlimited default"
        );
        assert_eq!(UpstreamConfig::response_cap(&c.chat), 0);
    }

    #[test]
    fn usage_is_read_only_from_well_typed_non_negative_integers() {
        let full = br#"{"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
        assert_eq!(
            usage_from_chat_json(full),
            Usage {
                prompt_tokens: Some(5),
                completion_tokens: Some(2),
                total_tokens: Some(7),
                ..Default::default()
            }
        );
        assert_eq!(
            usage_from_chat_json(
                br#"{"usage":{"prompt_tokens":5,"completion_tokens":"x","total_tokens":7.5}}"#
            ),
            Usage {
                prompt_tokens: Some(5),
                completion_tokens: None,
                total_tokens: None,
                ..Default::default()
            },
            "the well-typed count is kept, the ill-typed ones omitted"
        );
        for none in [
            &br#"{"object":"chat.completion"}"#[..],
            b"not json",
            b"",
            br#"{"usage":null}"#,
            br#"{"usage":"x"}"#,
            br#"{"usage":{}}"#,
            br#"{"usage":{"prompt_tokens":-1,"total_tokens":1.5}}"#,
            br#"[1]"#,
            // a positional ARRAY is not a chunk, even when its first element looks like one
            br#"[{"total_tokens":4}]"#,
            br#"[{"usage":{"total_tokens":4}}]"#,
            br#"[null,{"total_tokens":4}]"#,
        ] {
            assert_eq!(
                usage_from_chat_json(none),
                Usage::default(),
                "{}",
                String::from_utf8_lossy(none)
            );
        }
    }

    /// Spec §3.4, the streamed-usage table, row by row. Mutations 5 and 6 must make this fail.
    #[test]
    fn the_sse_scanner_reads_only_the_usage_chunk_and_never_invents_or_panics() {
        let scan = |blocks: &[&str]| {
            let mut u = Usage::default();
            for b in blocks {
                scan_sse_block(b, &mut u);
            }
            u
        };
        let content =
            "data: {\"id\":\"c\",\"choices\":[{\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n";
        let usage = "data: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7}}\n\n";
        let want = Usage {
            prompt_tokens: Some(3),
            completion_tokens: Some(4),
            total_tokens: Some(7),
            ..Default::default()
        };
        // the real OpenAI order: content chunks (usage null), the empty-choices usage chunk, [DONE]
        assert_eq!(scan(&[content, content, usage, "data: [DONE]\n\n"]), want);
        // [DONE] before any usage never invents any
        assert_eq!(
            scan(&[content, "data: [DONE]\n\n"]),
            Usage::default(),
            "no usage, none invented"
        );
        for sentinel in [
            "data: [DONE]\n\n",
            "data:[DONE]\n\n",
            "data: [DONE] \n\n",
            "event: done\ndata: [DONE]\n\n",
        ] {
            assert_eq!(scan(&[sentinel]), Usage::default(), "{sentinel:?}");
            assert_eq!(
                scan(&[usage, sentinel]),
                want,
                "[DONE] after usage keeps it: {sentinel:?}"
            );
        }
        // keep-alive comments, id/retry/event-only blocks, a block with no data line
        for noise in [
            ": keep-alive\n\n",
            "event: ping\n\n",
            "id: 7\nretry: 3000\n\n",
            "\n\n",
            "data:\n\n",
        ] {
            assert_eq!(
                scan(&[usage, noise]),
                want,
                "{noise:?} must not disturb usage"
            );
            assert_eq!(scan(&[noise]), Usage::default(), "{noise:?}");
        }
        // non-JSON and non-object data are ignored, never a panic, never usage
        for junk in [
            "data: not json\n\n",
            "data: [1,2]\n\n",
            "data: \"usage\"\n\n",
            "data: 5\n\n",
            "data: {\"usage\":\n\n",
        ] {
            assert_eq!(scan(&[usage, junk]), want, "{junk:?}");
            assert_eq!(scan(&[junk]), Usage::default(), "{junk:?}");
        }
        // positional ARRAYS never yield usage (serde would read `[{...}]` as the struct): mutation 16
        for arr in [
            "data: [{\"total_tokens\":4}]\n\n",
            "data: [{\"usage\":{\"total_tokens\":4}}]\n\n",
            "data:  [null, {\"total_tokens\":4}]\n\n",
        ] {
            assert_eq!(scan(&[arr]), Usage::default(), "{arr:?}");
            assert_eq!(
                scan(&[usage, arr]),
                want,
                "{arr:?} must not disturb good usage either"
            );
        }
        // usage null / absent / empty / ill-typed never erases a GOOD value
        for weak in [
            "data: {\"usage\":null}\n\n",
            "data: {\"choices\":[]}\n\n",
            "data: {\"usage\":{}}\n\n",
            "data: {\"usage\":{\"prompt_tokens\":\"x\"}}\n\n",
            "data: {\"usage\":\"x\"}\n\n",
        ] {
            assert_eq!(scan(&[usage, weak]), want, "{weak:?}");
            assert_eq!(scan(&[weak]), Usage::default(), "{weak:?}");
        }
        // a later GOOD usage replaces an earlier one (providers that repeat usage: last wins)
        let later = "data: {\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":9,\"total_tokens\":18}}\n\n";
        assert_eq!(
            scan(&[usage, later]),
            Usage {
                prompt_tokens: Some(9),
                completion_tokens: Some(9),
                total_tokens: Some(18),
                ..Default::default()
            }
        );
        // a partially well-typed usage is kept as far as it goes
        assert_eq!(
            scan(&["data: {\"usage\":{\"total_tokens\":4}}\n\n"]),
            Usage {
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(4),
                ..Default::default()
            }
        );
        // `choices` and everything else are never inspected
        assert_eq!(
            scan(&["data: {\"choices\":\"garbage\",\"usage\":{\"total_tokens\":1}}\n\n"])
                .total_tokens,
            Some(1)
        );
    }

    #[test]
    fn the_operation_declares_its_wire_contract() {
        assert_eq!(Chat::NAME, "chat");
        assert!(matches!(Chat::target(), Target::Chat));
        assert_eq!(
            Chat::quota_kind(),
            QuotaKind::LlmCall,
            "shared with /v1/messages (R6)"
        );
        assert_eq!(Chat::OVERSIZE, Reason::UpstreamResponseTooLarge);
        assert_eq!(Chat::ERROR_SHAPE, ErrorShape::OpenAi);
        assert!(Chat::wants_stream(&ParsedChat {
            model: "m".into(),
            stream: true,
            upstream_body: None,
            caller_wants_usage: false,
            max_output: 1
        }));
        assert!(!Chat::wants_stream(&ParsedChat {
            model: "m".into(),
            stream: false,
            upstream_body: None,
            caller_wants_usage: false,
            max_output: 1
        }));
        // No caller header is derived for the upstream, whatever the caller sent (R5, D9).
        let mut h = HeaderMap::new();
        for (k, val) in [
            ("authorization", "Bearer x"),
            ("x-api-key", "k"),
            ("openai-organization", "o"),
            ("anthropic-version", "2023-06-01"),
        ] {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                val.parse().unwrap(),
            );
        }
        assert!(Chat::forward_headers(&h).is_empty());
    }

    /// S2-1: a streamed call always asks the upstream for usage, merging into an existing object.
    #[test]
    fn a_streamed_call_gets_include_usage_merged_into_its_stream_options() {
        let body = |extra: serde_json::Value| {
            let mut b = ok_body();
            b["stream"] = true.into();
            if !extra.is_null() {
                b["stream_options"] = extra;
            }
            b
        };
        let sent = |p: &ParsedChat| -> serde_json::Value {
            serde_json::from_slice(p.upstream_body.as_ref().unwrap()).unwrap()
        };
        let p = v(body(serde_json::Value::Null)).unwrap();
        assert_eq!(
            sent(&p)["stream_options"],
            serde_json::json!({"include_usage": true})
        );
        assert!(!p.caller_wants_usage && Chat::strips_usage_events(&p));
        assert_eq!(
            sent(&p)["messages"],
            ok_body()["messages"],
            "the rest is kept"
        );
        let p = v(body(serde_json::json!({"include_usage": false, "x": 1}))).unwrap();
        assert_eq!(
            sent(&p)["stream_options"],
            serde_json::json!({"include_usage": true, "x": 1})
        );
        assert!(Chat::strips_usage_events(&p));
        let p = v(body(serde_json::json!({"include_usage": true, "x": 1}))).unwrap();
        assert_eq!(
            sent(&p)["stream_options"],
            serde_json::json!({"include_usage": true, "x": 1})
        );
        assert!(p.caller_wants_usage && !Chat::strips_usage_events(&p));
        let p = v(ok_body()).unwrap();
        assert!(
            p.upstream_body.is_none() && !Chat::strips_usage_events(&p),
            "buffered: verbatim"
        );
    }

    #[test]
    fn only_the_usage_only_chunk_is_stripped() {
        let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3}}\n\n";
        assert!(is_usage_only_chunk(usage));
        for keep in [
            "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}],\"usage\":null}\n\n",
            "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":3}}\n\n",
            "data: {\"choices\":[]}\n\n",
            "data: [DONE]\n\n",
            ": keep-alive\n\n",
        ] {
            assert!(!is_usage_only_chunk(keep), "{keep}");
        }
    }

    /// S2-5: cached prompt tokens are read and split like the coordinator's own decoder.
    #[test]
    fn cached_prompt_tokens_become_cache_read() {
        let u = usage_from_chat_json(
            br#"{"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":40,"audio_tokens":1}}}"#,
        );
        assert_eq!(u.cached_tokens, Some(40));
        let m = Chat::measured(&u, "m").unwrap().split;
        assert_eq!((m.uncached_input, m.cache_read, m.output), (60, 40, 7));
        // cached never exceeds the prompt; ill-typed details are ignored
        let u = usage_from_chat_json(
            br#"{"usage":{"prompt_tokens":5,"prompt_tokens_details":{"cached_tokens":9}}}"#,
        );
        let m = Chat::measured(&u, "m").unwrap().split;
        assert_eq!((m.uncached_input, m.cache_read), (0, 5));
        let u =
            usage_from_chat_json(br#"{"usage":{"prompt_tokens":5,"prompt_tokens_details":"x"}}"#);
        assert_eq!(Chat::measured(&u, "m").unwrap().split.uncached_input, 5);
    }

    #[test]
    fn the_reserve_estimate_uses_the_larger_of_the_two_output_bounds() {
        let est = |extra: serde_json::Value| {
            let mut b =
                serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
            for (k, val) in extra.as_object().unwrap() {
                b[k] = val.clone();
            }
            let bytes = b.to_string().into_bytes();
            let p = validate(&cfg(), &bytes).unwrap();
            <Chat as Operation>::reserve_estimate(&p, bytes.len())
        };
        let input = |e: crate::usage::Estimate| e.input_tokens;
        let a = est(serde_json::json!({"max_completion_tokens": 7}));
        assert_eq!(a.output_tokens, 7);
        assert!(input(a) > 0);
        assert_eq!(est(serde_json::json!({"max_tokens": 9})).output_tokens, 9);
        assert_eq!(
            est(serde_json::json!({"max_tokens": 9, "max_completion_tokens": 7})).output_tokens,
            9
        );
        assert_eq!(
            est(serde_json::json!({"max_tokens": 7, "max_completion_tokens": 9})).output_tokens,
            9
        );
        let body = br#"{"model":"m","max_tokens":1,"messages":[{}]}"#;
        assert_eq!(
            <Chat as Operation>::reserve_estimate(&validate(&cfg(), body).unwrap(), 400)
                .input_tokens,
            100
        );
    }
}

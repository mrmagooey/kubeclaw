//! `POST /v1/embeddings` (docs/specs/2026-10-05-v2-gateway-embeddings.md §3): an
//! OpenAI-compatible embeddings call under the gateway's usual intersection, budget, quota
//! and audit. The body is forwarded VERBATIM; this module only validates it (§3.2), names its
//! upstream and quota kind, and reads usage for the log line. Everything else is the shared
//! pipeline in `operation.rs`.
use super::error::{ErrorShape, Reason};
use super::operation::{Operation, RequestLog};
use super::wire::{self, bad, has_duplicate_top_level_key, top_level_usage, Scalar, Walked};
use super::{GatewayConfig, GatewayState, Target, UpstreamConfig};
use crate::llm::upstream::UpstreamRoute;
use crate::quota::QuotaKind;
use axum::http::{HeaderMap, HeaderName, HeaderValue};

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

pub(crate) use super::wire::Usage;

const TOO_MANY_MSG: &str = "invalid_request_error: input must have between 1 and 256 items";
/// The visitor's early-abort marker. Only `InputShape`'s visitor ever raises it, so no wire
/// input can forge it.
const TOO_MANY_SENTINEL: &str = "kubeclaw: input item cap exceeded";

/// Typed, streaming validation (risk 161): the body is walked once by serde visitors that
/// record only the SHAPE of the fields the gateway checks. No `Value` tree and no per-element
/// allocation, and the `input` walk stops at the 257th item, so a body of millions of tiny
/// items never costs more than the cap.
mod shape {
    use super::{MAX_INPUT_ITEMS, TOO_MANY_SENTINEL};
    use crate::gateway::wire::{drain_map, drain_seq, Scalar, Skip};
    use serde::de::{
        self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
    };
    use std::fmt;

    pub(super) enum InputShape {
        Str { empty: bool },
        Arr { len: usize, items_ok: bool },
        Other,
    }

    #[derive(Default)]
    pub(super) struct Fields {
        pub model: Option<Scalar>,
        pub input: Option<InputShape>,
        pub encoding_format: Option<Scalar>,
        pub dimensions: Option<Scalar>,
        pub user: Option<Scalar>,
    }

    /// One token id: an integer `0..=u32::MAX`.
    struct TokenId(bool);
    struct TokenV;
    impl<'de> Visitor<'de> for TokenV {
        type Value = TokenId;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_u64<E>(self, v: u64) -> Result<TokenId, E> {
            Ok(TokenId(v <= u64::from(u32::MAX)))
        }
        fn visit_i64<E>(self, _: i64) -> Result<TokenId, E> {
            Ok(TokenId(false))
        }
        fn visit_f64<E>(self, _: f64) -> Result<TokenId, E> {
            Ok(TokenId(false))
        }
        fn visit_bool<E>(self, _: bool) -> Result<TokenId, E> {
            Ok(TokenId(false))
        }
        fn visit_str<E>(self, _: &str) -> Result<TokenId, E> {
            Ok(TokenId(false))
        }
        fn visit_unit<E>(self) -> Result<TokenId, E> {
            Ok(TokenId(false))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<TokenId, A::Error> {
            drain_seq(a).map(|()| TokenId(false))
        }
        fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<TokenId, A::Error> {
            drain_map(a).map(|()| TokenId(false))
        }
    }
    impl<'de> Deserialize<'de> for TokenId {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(TokenV)
        }
    }

    /// One `input` item: a non-empty string, or a non-empty array of token ids.
    struct Item(bool);
    struct ItemV;
    impl<'de> Visitor<'de> for ItemV {
        type Value = Item;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, v: &str) -> Result<Item, E> {
            Ok(Item(!v.is_empty()))
        }
        fn visit_u64<E>(self, _: u64) -> Result<Item, E> {
            Ok(Item(false))
        }
        fn visit_i64<E>(self, _: i64) -> Result<Item, E> {
            Ok(Item(false))
        }
        fn visit_f64<E>(self, _: f64) -> Result<Item, E> {
            Ok(Item(false))
        }
        fn visit_bool<E>(self, _: bool) -> Result<Item, E> {
            Ok(Item(false))
        }
        fn visit_unit<E>(self) -> Result<Item, E> {
            Ok(Item(false))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Item, A::Error> {
            let (mut n, mut ok) = (0usize, true);
            while let Some(TokenId(t)) = a.next_element()? {
                n += 1;
                ok &= t;
            }
            Ok(Item(ok && n > 0))
        }
        fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Item, A::Error> {
            drain_map(a).map(|()| Item(false))
        }
    }
    impl<'de> Deserialize<'de> for Item {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(ItemV)
        }
    }

    struct InputV;
    impl<'de> Visitor<'de> for InputV {
        type Value = InputShape;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, v: &str) -> Result<InputShape, E> {
            Ok(InputShape::Str {
                empty: v.is_empty(),
            })
        }
        fn visit_u64<E>(self, _: u64) -> Result<InputShape, E> {
            Ok(InputShape::Other)
        }
        fn visit_i64<E>(self, _: i64) -> Result<InputShape, E> {
            Ok(InputShape::Other)
        }
        fn visit_f64<E>(self, _: f64) -> Result<InputShape, E> {
            Ok(InputShape::Other)
        }
        fn visit_bool<E>(self, _: bool) -> Result<InputShape, E> {
            Ok(InputShape::Other)
        }
        fn visit_unit<E>(self) -> Result<InputShape, E> {
            Ok(InputShape::Other)
        }
        fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<InputShape, A::Error> {
            drain_map(a).map(|()| InputShape::Other)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<InputShape, A::Error> {
            let (mut len, mut items_ok) = (0usize, true);
            while let Some(Item(ok)) = a.next_element()? {
                len += 1;
                if len > MAX_INPUT_ITEMS {
                    // Stop reading: nothing after the cap is ever parsed.
                    return Err(de::Error::custom(TOO_MANY_SENTINEL));
                }
                items_ok &= ok;
            }
            Ok(InputShape::Arr { len, items_ok })
        }
    }
    impl<'de> Deserialize<'de> for InputShape {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(InputV)
        }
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
                    "input" => self.0.input = Some(m.next_value()?),
                    "encoding_format" => self.0.encoding_format = Some(m.next_value()?),
                    "dimensions" => self.0.dimensions = Some(m.next_value()?),
                    "user" => self.0.user = Some(m.next_value()?),
                    _ => {
                        m.next_value::<Skip>()?;
                    }
                }
            }
            Ok(())
        }
    }
    /// A seed, so a partial walk (the early abort) keeps what it saw (`model`).
    impl<'de> DeserializeSeed<'de> for &mut Fields {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_map(FieldsV(self))
        }
    }
}

use shape::{Fields, InputShape};

fn check_model(config: &GatewayConfig, model: Option<&Scalar>) -> Result<String, Reason> {
    UpstreamConfig::require_model(&config.embeddings, model).map(str::to_string)
}

fn validate_input(input: Option<&InputShape>) -> Result<(), Reason> {
    match input {
        None => Err(bad("invalid_request_error: input is required")),
        Some(InputShape::Str { empty: true }) => {
            Err(bad("invalid_request_error: input must not be empty"))
        }
        Some(InputShape::Str { .. }) => Ok(()),
        Some(InputShape::Arr { len, items_ok }) => {
            if *len == 0 || *len > MAX_INPUT_ITEMS {
                Err(bad(TOO_MANY_MSG))
            } else if *items_ok {
                Ok(())
            } else {
                Err(bad(ITEMS_MSG))
            }
        }
        Some(InputShape::Other) => Err(bad(
            "invalid_request_error: input must be a string or an array",
        )),
    }
}

/// Spec §3.2, in the table's order; all in memory (pipeline step 3a). Typed and streaming:
/// see `shape`. One ordering note (spec §12): when `input` exceeds the cap the walk stops
/// there, so the verdict is the model's (if `model` came first and is bad) else "too many";
/// the duplicate-key pass is skipped for such a body (refused either way).
pub(crate) fn validate(config: &GatewayConfig, body: &[u8]) -> Result<ParsedEmbeddings, Reason> {
    let mut f = Fields::default();
    match wire::walk(body, &mut f, Some(TOO_MANY_SENTINEL)) {
        Walked::NotJson => return Err(bad("invalid_request_error: body is not valid JSON")),
        Walked::NotObject => return Err(bad("invalid_request_error: body must be a JSON object")),
        Walked::Aborted => {
            check_model(config, f.model.as_ref())?;
            return Err(bad(TOO_MANY_MSG));
        }
        Walked::Done => {}
    }
    if has_duplicate_top_level_key(body) {
        return Err(bad(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let model = check_model(config, f.model.as_ref())?;
    validate_input(f.input.as_ref())?;
    if let Some(e) = &f.encoding_format {
        if !matches!(e, Scalar::Str(s) if s == "float" || s == "base64") {
            return Err(bad(
                "invalid_request_error: encoding_format must be \"float\" or \"base64\"",
            ));
        }
    }
    if let Some(d) = &f.dimensions {
        if !matches!(d, Scalar::U64(n) if (1..=MAX_DIMENSIONS).contains(n)) {
            return Err(bad(
                "invalid_request_error: dimensions must be an integer between 1 and 65536",
            ));
        }
    }
    if f.user
        .as_ref()
        .is_some_and(|u| !matches!(u, Scalar::Str(_)))
    {
        return Err(bad("invalid_request_error: user must be a string"));
    }
    Ok(ParsedEmbeddings { model })
}

/// Usage for the log line only; typed, never panics, absent or ill-typed => omitted.
pub(crate) fn usage_from_embeddings_json(body: &[u8]) -> Usage {
    top_level_usage(body).unwrap_or_default()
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
        UpstreamConfig::route(&state.config.embeddings)
    }
    fn max_response_bytes(state: &GatewayState) -> usize {
        UpstreamConfig::response_cap(&state.config.embeddings)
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
    fn measured(usage: &Usage, model: &str) -> Option<crate::usage::Measured> {
        // Input tokens only (the output is 0): `prompt_tokens`, else the `total_tokens` of a response that reports only that.
        let n = usage.prompt_tokens.or(usage.total_tokens)?;
        Some(crate::usage::Measured {
            model: model.to_string(),
            split: crate::usage::Split {
                uncached_input: u32::try_from(n).unwrap_or(u32::MAX),
                ..Default::default()
            },
        })
    }
    fn reserve_estimate(_: &ParsedEmbeddings, body_len: usize) -> crate::usage::Estimate {
        crate::usage::Estimate::of_body(body_len, 0)
    }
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
            run_scope: Default::default(),
            max_pre_auth: crate::gateway::permits::DEFAULT_MAX_PRE_AUTH,
            pools: crate::gateway::permits::PoolConfig::default(),
            messages_server_tools: vec![],
            max_service_calls_per_minute: 3000,
            allowed_models: vec![],
            max_tokens_cap: 1,
            max_nested_calls_per_turn: 1,
            max_nested_calls_per_task: 256,
            max_depth: 1,
            identity_token_max_bytes: 4096,
            embeddings: Some(EmbeddingsConfig {
                upstream: "embeddings".into(),
                path: "/v1/embeddings".into(),
                models: vec!["m".into(), "m-2".into()],
                max_response_bytes: 1024,
            }),
            chat: None,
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

    /// Risk 161: the walk stops at the 257th item, so nothing after the cap is parsed
    /// (garbage there is "too many", not "invalid JSON") and no `Value` tree is built.
    #[test]
    fn the_item_cap_is_enforced_before_the_array_is_fully_parsed() {
        let mut body = String::from(r#"{"model":"m","input":["#);
        body.push_str(&vec!["[1]"; 257].join(","));
        body.push_str(",@@garbage");
        assert_eq!(
            validate(&cfg(), body.as_bytes()).err(),
            Some(Reason::InvalidRequest(TOO_MANY_MSG))
        );
        // a bad model that came first still wins (table order)
        let body = body.replace(r#""model":"m""#, r#""model":"nope""#);
        assert_eq!(
            validate(&cfg(), body.as_bytes()).err(),
            Some(Reason::ModelNotAllowed)
        );
        // 4 MiB of small ints inside ONE token array is walked without a tree and accepted
        let big = format!(
            r#"{{"model":"m","input":[[{}]]}}"#,
            vec!["1"; 2_000_000].join(",")
        );
        assert!(validate(&cfg(), big.as_bytes()).is_ok());
    }

    #[test]
    fn non_utf8_and_over_deep_bodies_are_not_valid_json() {
        let not_json = Some(Reason::InvalidRequest(
            "invalid_request_error: body is not valid JSON",
        ));
        assert_eq!(
            validate(&cfg(), b"{\"model\":\"m\",\"input\":\"\xff\xfe\"}").err(),
            not_json
        );
        let deep = format!(
            r#"{{"model":"m","input":"x","x":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(validate(&cfg(), deep.as_bytes()).err(), not_json);
        // malformed array is invalid JSON, a well-formed one is "not an object"
        assert_eq!(validate(&cfg(), b"[1,").err(), not_json);
    }

    #[test]
    fn usage_keeps_the_well_typed_half() {
        assert_eq!(
            usage_from_embeddings_json(
                br#"{"data":[{"embedding":[0.1]}],"usage":{"prompt_tokens":5,"total_tokens":"x"}}"#
            ),
            Usage {
                prompt_tokens: Some(5),
                total_tokens: None,
                ..Default::default()
            }
        );
    }

    /// A positional ARRAY is not a response object: serde's derive would read `[{...},null]`
    /// as a struct and invent usage for the log line (G4b final review). Object = control.
    #[test]
    fn usage_is_never_invented_from_a_positional_array() {
        for none in [
            &br#"[{"total_tokens":4},null]"#[..],
            br#"[{"prompt_tokens":5,"total_tokens":4}]"#,
            br#"  [null,{"total_tokens":4}]"#,
        ] {
            assert_eq!(
                usage_from_embeddings_json(none),
                Usage::default(),
                "{}",
                String::from_utf8_lossy(none)
            );
        }
        assert_eq!(
            usage_from_embeddings_json(br#"{"usage":{"total_tokens":4}}"#).total_tokens,
            Some(4),
            "control: the object form is read"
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
                total_tokens: Some(7),
                ..Default::default()
            }
        );
        assert_eq!(
            usage_from_embeddings_json(br#"{"usage":{"prompt_tokens":5}}"#),
            Usage {
                prompt_tokens: Some(5),
                total_tokens: None,
                ..Default::default()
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

    #[test]
    fn the_reserve_estimate_is_the_body_over_four_and_no_output() {
        let e =
            <Embeddings as Operation>::reserve_estimate(&ParsedEmbeddings { model: "m".into() }, 9);
        assert_eq!((e.input_tokens, e.output_tokens), (3, 0));
    }
}

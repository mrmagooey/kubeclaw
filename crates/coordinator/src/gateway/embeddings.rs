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
    use serde::de::{
        self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
    };
    use std::fmt;

    /// A scalar field's shape; anything else (bool, null, float, negative, array, object) is `Other`.
    pub(super) enum Scalar {
        Str(String),
        U64(u64),
        Other,
    }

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

    /// Skips one value WITHOUT `IgnoredAny`: serde_json skips that iteratively with no depth
    /// limit, whereas `deserialize_any` enforces the same 128-deep recursion limit the old
    /// whole-body `Value` parse did (an over-deep body is "not valid JSON").
    pub(super) struct Skip;
    struct SkipV;
    impl<'de> Visitor<'de> for SkipV {
        type Value = Skip;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, _: &str) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_unit<E>(self) -> Result<Skip, E> {
            Ok(Skip)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Skip, A::Error> {
            drain_seq(a).map(|()| Skip)
        }
        fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Skip, A::Error> {
            drain_map(a).map(|()| Skip)
        }
    }
    impl<'de> Deserialize<'de> for Skip {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(SkipV)
        }
    }

    fn drain_seq<'de, A: SeqAccess<'de>>(mut a: A) -> Result<(), A::Error> {
        while a.next_element::<Skip>()?.is_some() {}
        Ok(())
    }
    fn drain_map<'de, A: MapAccess<'de>>(mut a: A) -> Result<(), A::Error> {
        while a.next_entry::<Skip, Skip>()?.is_some() {}
        Ok(())
    }

    struct ScalarV;
    impl<'de> Visitor<'de> for ScalarV {
        type Value = Scalar;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, v: &str) -> Result<Scalar, E> {
            Ok(Scalar::Str(v.to_string()))
        }
        fn visit_string<E>(self, v: String) -> Result<Scalar, E> {
            Ok(Scalar::Str(v))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Scalar, E> {
            Ok(Scalar::U64(v))
        }
        fn visit_i64<E>(self, _: i64) -> Result<Scalar, E> {
            Ok(Scalar::Other)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Scalar, E> {
            Ok(Scalar::Other)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Scalar, E> {
            Ok(Scalar::Other)
        }
        fn visit_unit<E>(self) -> Result<Scalar, E> {
            Ok(Scalar::Other)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Scalar, A::Error> {
            drain_seq(a).map(|()| Scalar::Other)
        }
        fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Scalar, A::Error> {
            drain_map(a).map(|()| Scalar::Other)
        }
    }
    impl<'de> Deserialize<'de> for Scalar {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(ScalarV)
        }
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

    /// A response's `usage` object read leniently: any non-integer count is simply absent.
    #[derive(Default)]
    pub(super) struct UsageShape {
        pub prompt_tokens: Option<u64>,
        pub total_tokens: Option<u64>,
    }
    struct UsageV;
    impl<'de> Visitor<'de> for UsageV {
        type Value = UsageShape;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, _: &str) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_u64<E>(self, _: u64) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_i64<E>(self, _: i64) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_f64<E>(self, _: f64) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_bool<E>(self, _: bool) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_unit<E>(self) -> Result<UsageShape, E> {
            Ok(UsageShape::default())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<UsageShape, A::Error> {
            drain_seq(a).map(|()| UsageShape::default())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<UsageShape, A::Error> {
            let mut u = UsageShape::default();
            while let Some(k) = m.next_key::<String>()? {
                let n = |s: Scalar| {
                    if let Scalar::U64(n) = s {
                        Some(n)
                    } else {
                        None
                    }
                };
                match k.as_str() {
                    "prompt_tokens" => u.prompt_tokens = n(m.next_value()?),
                    "total_tokens" => u.total_tokens = n(m.next_value()?),
                    _ => {
                        m.next_value::<Skip>()?;
                    }
                }
            }
            Ok(u)
        }
    }
    impl<'de> Deserialize<'de> for UsageShape {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(UsageV)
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

    pub(super) enum Walked {
        Done,
        /// The 257th `input` item was reached; the rest of the body was not read.
        TooMany,
        NotJson,
        NotObject,
    }

    pub(super) fn walk(body: &[u8], fields: &mut Fields) -> Walked {
        let mut de = serde_json::Deserializer::from_slice(body);
        let r = fields.deserialize(&mut de).and_then(|()| de.end());
        match r {
            Ok(()) => Walked::Done,
            Err(e) if e.to_string().starts_with(TOO_MANY_SENTINEL) => Walked::TooMany,
            // A well-formed non-object (`[1]`, `5`) is a type error; malformed JSON is not.
            Err(e) if e.is_data() && serde_json::from_slice::<Skip>(body).is_ok() => {
                Walked::NotObject
            }
            Err(_) => Walked::NotJson,
        }
    }
}

use shape::{Fields, InputShape, Scalar, Walked};

fn check_model(config: &GatewayConfig, model: Option<&Scalar>) -> Result<String, Reason> {
    let Some(Scalar::Str(model)) = model else {
        return Err(bad("invalid_request_error: model must be a string"));
    };
    // `route()` answered `operation_not_configured` before this; fail closed regardless.
    let emb = config
        .embeddings
        .as_ref()
        .ok_or(Reason::OperationNotConfigured)?;
    // Exact match: no trim, no case-folding (spec D3).
    if !emb.models.iter().any(|m| m == model) {
        return Err(Reason::ModelNotAllowed);
    }
    Ok(model.clone())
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
    match shape::walk(body, &mut f) {
        Walked::NotJson => return Err(bad("invalid_request_error: body is not valid JSON")),
        Walked::NotObject => return Err(bad("invalid_request_error: body must be a JSON object")),
        Walked::TooMany => {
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
    #[derive(serde::Deserialize)]
    struct Resp {
        usage: Option<shape::UsageShape>,
        #[allow(dead_code)]
        data: Option<shape::Skip>,
    }
    match serde_json::from_slice::<Resp>(body) {
        Ok(Resp { usage: Some(u), .. }) => Usage {
            prompt_tokens: u.prompt_tokens,
            total_tokens: u.total_tokens,
        },
        _ => Usage::default(),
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
                total_tokens: None
            }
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

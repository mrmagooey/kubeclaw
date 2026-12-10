//! Wire helpers shared by every gateway operation and `/mcp` (docs/specs/2026-10-05-v2-gateway-chat.md
//! R10): the parser-differential guards, the capped body read, and the typed streaming-walk
//! primitives that let an operation validate a body by SHAPE without building a
//! `serde_json::Value` tree (G4 risk 161). Moved out of `messages.rs` and `embeddings.rs` when
//! the third operation arrived (G4 R13); nothing here is operation-specific.
use super::error::Reason;
use super::{GatewayState, BODY_CAP_BYTES};
use axum::body::Body;
use axum::http::HeaderMap;
use serde::de::{Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// Simple Unicode case folding of a key (each char upper- then lower-cased, so U+017F LONG S
/// folds to `s` and U+212A KELVIN SIGN to `k`). Go-style upstreams match JSON keys
/// case-insensitively this way with last-key-wins, so two top-level keys equal under this
/// fold are as dangerous as a byte-identical repeat (G4b final review).
fn fold_key(k: &str) -> String {
    k.chars()
        .flat_map(|c| c.to_uppercase())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Parser-differential guard. `serde_json::Value` keeps the LAST of a repeated
/// key, but the original bytes are forwarded verbatim and the upstream may honour
/// the FIRST, so a duplicate `model`/`max_tokens` could pass the allow-list and
/// cap here yet run differently there. Any repeated TOP-LEVEL key is refused, and so are
/// two keys that differ only by Unicode case folding (`model` / `MODEL` / `MAX_TOKENS`;
/// see `fold_key`), which case-insensitive upstreams treat as the same field.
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
                    if !seen.insert(fold_key(&k)) {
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

/// What the `/v1/messages` key scan found wrong (first violation wins). Each is a fixed 400 text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessagesKeyViolation {
    /// A top-level key that folds to `mcp_servers` (any spelling).
    McpServers,
    /// A top-level key that folds to `tools` but is not exactly `tools`.
    ToolsKeySpelling,
    /// A repeated or case-fold-equal key inside one `tools[]` object.
    ToolKeyDuplicate,
    /// A key inside a `tools[]` object that folds to `type` but is not exactly `type`.
    ToolTypeKeySpelling,
    /// (chat) A top-level key that folds to `web_search_options`.
    WebSearchOptions,
    /// The body did not parse: fail closed.
    Malformed,
}

type Found = Option<MessagesKeyViolation>;

/// Keeps the first violation, except that the soft `WebSearchOptions` one (an operator may allow it)
/// never masks a later real violation: key order must not matter.
fn merge_found(found: Found, new: Found) -> Found {
    match (found, new) {
        (None, n) => n,
        (Some(MessagesKeyViolation::WebSearchOptions), Some(n)) => Some(n),
        (f, _) => f,
    }
}

/// One `tools[]` entry: its keys are checked for repeats under `fold_key` and for a `type`
/// spelled any other way. Anything but an object yields nothing (shape is checked on the `Value`).
struct ToolEntryKeys(Found);

impl<'de> Deserialize<'de> for ToolEntryKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ToolEntryKeys;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<ToolEntryKeys, A::Error> {
                let mut seen = std::collections::HashSet::new();
                let mut found: Found = None;
                while let Some(k) = m.next_key::<String>()? {
                    let folded = fold_key(&k);
                    if !seen.insert(folded.clone()) {
                        found = found.or(Some(MessagesKeyViolation::ToolKeyDuplicate));
                    } else if folded == "type" && k != "type" {
                        found = found.or(Some(MessagesKeyViolation::ToolTypeKeySpelling));
                    }
                    m.next_value::<serde::de::IgnoredAny>()?;
                }
                Ok(ToolEntryKeys(found))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<ToolEntryKeys, A::Error> {
                while s.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(ToolEntryKeys(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
            fn visit_unit<E>(self) -> Result<ToolEntryKeys, E> {
                Ok(ToolEntryKeys(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// The value of a top-level `tools` key: when it is an array, every entry is scanned.
struct ToolsKeys(Found);

impl<'de> Deserialize<'de> for ToolsKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ToolsKeys;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<ToolsKeys, A::Error> {
                let mut found: Found = None;
                while let Some(ToolEntryKeys(f)) = s.next_element::<ToolEntryKeys>()? {
                    found = found.or(f);
                }
                Ok(ToolsKeys(found))
            }
            fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<ToolsKeys, A::Error> {
                drain_map(a)?;
                Ok(ToolsKeys(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
            fn visit_unit<E>(self) -> Result<ToolsKeys, E> {
                Ok(ToolsKeys(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// The top-level object of a `/v1/messages` (`CHAT` false) or `/v1/chat/completions` (`CHAT` true) body,
/// scanned for the D8 key rules.
struct MessagesKeys<const CHAT: bool>(Found);

impl<'de, const CHAT: bool> Deserialize<'de> for MessagesKeys<CHAT> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<const C: bool>;
        impl<'de, const C: bool> Visitor<'de> for V<C> {
            type Value = MessagesKeys<C>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<MessagesKeys<C>, A::Error> {
                let mut found: Found = None;
                while let Some(k) = m.next_key::<String>()? {
                    match fold_key(&k).as_str() {
                        "web_search_options" if C => {
                            found =
                                merge_found(found, Some(MessagesKeyViolation::WebSearchOptions));
                            m.next_value::<serde::de::IgnoredAny>()?;
                        }
                        "mcp_servers" if !C => {
                            found = merge_found(found, Some(MessagesKeyViolation::McpServers));
                            m.next_value::<serde::de::IgnoredAny>()?;
                        }
                        "tools" if k != "tools" => {
                            found =
                                merge_found(found, Some(MessagesKeyViolation::ToolsKeySpelling));
                            m.next_value::<serde::de::IgnoredAny>()?;
                        }
                        "tools" => found = merge_found(found, m.next_value::<ToolsKeys>()?.0),
                        _ => {
                            m.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(MessagesKeys(found))
            }
        }
        d.deserialize_map(V::<CHAT>)
    }
}

/// D8 key rules, shared by `/v1/messages` and (`chat`) `/v1/chat/completions`: the first violation
/// in the body, or `None`. A body that does not parse fails closed. Run after
/// `has_duplicate_top_level_key`, so a top-level key appears once under the fold.
pub(crate) fn tool_key_violation(body: &[u8], chat: bool) -> Option<MessagesKeyViolation> {
    let r = if chat {
        serde_json::from_slice::<MessagesKeys<true>>(body).map(|k| k.0)
    } else {
        serde_json::from_slice::<MessagesKeys<false>>(body).map(|k| k.0)
    };
    r.unwrap_or(Some(MessagesKeyViolation::Malformed))
}

/// D8 tool policy (gateway gaps G7), the one implementation behind both routes. `prefixes` is
/// `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS`; `builtin` is the type always allowed (`custom` on
/// messages, `function` on chat). A tool without `type` is allowed on messages (user-defined) and
/// is not special on chat. The body is only read, never rewritten.
pub(crate) fn check_tool_policy(
    body: &[u8],
    prefixes: &[String],
    chat: bool,
) -> Result<(), Reason> {
    let builtin = if chat { "function" } else { "custom" };
    let allowed = |ty: &str| ty == builtin || prefixes.iter().any(|p| ty.starts_with(p.as_str()));
    match tool_key_violation(body, chat) {
        None => {}
        Some(MessagesKeyViolation::McpServers) => {
            return Err(bad(
                "invalid_request_error: mcp_servers is not accepted on this route",
            ))
        }
        Some(MessagesKeyViolation::ToolsKeySpelling) => {
            return Err(bad(
                "invalid_request_error: the tools key must be spelled exactly `tools`",
            ))
        }
        Some(MessagesKeyViolation::ToolKeyDuplicate) => {
            return Err(bad(
                "invalid_request_error: duplicate keys in a tools entry",
            ))
        }
        Some(MessagesKeyViolation::ToolTypeKeySpelling) => {
            return Err(bad(
                "invalid_request_error: a tools entry's type key must be spelled exactly `type`",
            ))
        }
        Some(MessagesKeyViolation::WebSearchOptions) => {
            if !allowed("web_search") {
                return Err(bad(
                    "invalid_request_error: web_search_options is not allowed on this gateway",
                ));
            }
        }
        Some(MessagesKeyViolation::Malformed) => {
            return Err(bad("invalid_request_error: body is not valid JSON"))
        }
    }
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| bad("invalid_request_error: body is not valid JSON"))?;
    let Some(tools) = v.get("tools") else {
        return Ok(());
    };
    let shape = "invalid_request_error: tools must be an array of objects";
    for entry in tools.as_array().ok_or_else(|| bad(shape))? {
        let entry = entry.as_object().ok_or_else(|| bad(shape))?;
        let ty = match entry.get("type") {
            None if !chat => continue,
            None => {
                return Err(bad(
                    "invalid_request_error: a tools entry's type must be a non-empty string",
                ))
            }
            Some(t) => t.as_str().filter(|t| !t.is_empty()).ok_or_else(|| {
                bad("invalid_request_error: a tools entry's type must be a non-empty string")
            })?,
        };
        if !allowed(ty) {
            return Err(bad(
                "invalid_request_error: this tool type is not allowed on this gateway",
            ));
        }
    }
    Ok(())
}

pub(crate) fn has_duplicate_top_level_key(body: &[u8]) -> bool {
    serde_json::from_slice::<UniqueTopLevelKeys<false>>(body).is_err()
}

/// `/mcp` variant: also refuses a repeated key inside the `params` object, which
/// carries the authorization-relevant `name` (same parser-differential reasoning).
pub(crate) fn has_duplicate_key_in_request_or_params(body: &[u8]) -> bool {
    serde_json::from_slice::<UniqueTopLevelKeys<true>>(body).is_err()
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
    read_capped_body_with(state, headers, body, BODY_CAP_BYTES).await
}

/// `read_capped_body` with an explicit cap (the task completion route's is larger, spec R17).
pub(crate) async fn read_capped_body_with(
    state: &GatewayState,
    headers: &HeaderMap,
    body: Body,
    cap: usize,
) -> Result<bytes::Bytes, Reason> {
    let declared_len = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared_len.is_some_and(|n| n > cap as u64) {
        tracing::warn!(
            reason = Reason::BodyTooLarge.code(),
            "gateway request refused"
        );
        return Err(Reason::BodyTooLarge);
    }
    match tokio::time::timeout(state.body_read_timeout, axum::body::to_bytes(body, cap)).await {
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

/// Implements the scalar `visit_*` methods of a visitor so each returns `$other`.
macro_rules! other_scalars {
    ($v:ty, $other:expr) => {
        fn visit_str<E>(self, _: &str) -> Result<$v, E> {
            Ok($other)
        }
        fn visit_u64<E>(self, _: u64) -> Result<$v, E> {
            Ok($other)
        }
        fn visit_i64<E>(self, _: i64) -> Result<$v, E> {
            Ok($other)
        }
        fn visit_f64<E>(self, _: f64) -> Result<$v, E> {
            Ok($other)
        }
        fn visit_bool<E>(self, _: bool) -> Result<$v, E> {
            Ok($other)
        }
        fn visit_unit<E>(self) -> Result<$v, E> {
            Ok($other)
        }
    };
}
pub(crate) use other_scalars;

/// A scalar field's shape; anything else (null, float, negative, array) is `Other`.
pub(crate) enum Scalar {
    Str(String),
    U64(u64),
    Bool(bool),
    Obj,
    Other,
}

/// Skips one value WITHOUT `IgnoredAny`: serde_json skips that iteratively with no depth
/// limit, whereas `deserialize_any` enforces the same 128-deep recursion limit the old
/// whole-body `Value` parse did (an over-deep body is "not valid JSON").
pub(crate) struct Skip;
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

pub(crate) fn drain_seq<'de, A: SeqAccess<'de>>(mut a: A) -> Result<(), A::Error> {
    while a.next_element::<Skip>()?.is_some() {}
    Ok(())
}
pub(crate) fn drain_map<'de, A: MapAccess<'de>>(mut a: A) -> Result<(), A::Error> {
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
    fn visit_bool<E>(self, v: bool) -> Result<Scalar, E> {
        Ok(Scalar::Bool(v))
    }
    fn visit_unit<E>(self) -> Result<Scalar, E> {
        Ok(Scalar::Other)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Scalar, A::Error> {
        drain_seq(a).map(|()| Scalar::Other)
    }
    fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Scalar, A::Error> {
        drain_map(a).map(|()| Scalar::Obj)
    }
}
impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ScalarV)
    }
}

/// Token usage for a log line only (never metering, risks 154/164): a response's `usage`
/// object read leniently, any non-integer count simply absent. Absent => omitted, never invented.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// `prompt_tokens_details.cached_tokens` (OpenAI prompt caching): the part of `prompt_tokens` served from the cache.
    pub cached_tokens: Option<u64>,
}
impl Usage {
    /// True when at least one well-typed count was read.
    pub(crate) fn any(&self) -> bool {
        self.prompt_tokens.is_some()
            || self.completion_tokens.is_some()
            || self.total_tokens.is_some()
    }
}

/// The one thing read from a response or an SSE event: its top-level `usage`. `null` and absent
/// are both `None` (serde's `Option` maps `null` to `None` before the visitor runs).
#[derive(serde::Deserialize)]
struct UsageCarrier {
    usage: Option<Usage>,
}

/// The top-level `usage` of a JSON OBJECT, else `None`. serde's derive would also read a
/// positional ARRAY as the struct (`[{"total_tokens":4},null]` would "have" usage), which is
/// data the upstream never meant as usage: anything that does not start with `{` carries none
/// (never invent usage). Shared by every operation's usage read.
pub(crate) fn top_level_usage(bytes: &[u8]) -> Option<Usage> {
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    serde_json::from_slice::<UsageCarrier>(bytes).ok()?.usage
}

/// The refusal every operation's validator raises for a bad field.
pub(crate) fn bad(msg: &'static str) -> Reason {
    Reason::InvalidRequest(msg)
}
struct UsageV;
impl<'de> Visitor<'de> for UsageV {
    type Value = Usage;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_str<E>(self, _: &str) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_u64<E>(self, _: u64) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_i64<E>(self, _: i64) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_f64<E>(self, _: f64) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_bool<E>(self, _: bool) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_unit<E>(self) -> Result<Usage, E> {
        Ok(Usage::default())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Usage, A::Error> {
        drain_seq(a).map(|()| Usage::default())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Usage, A::Error> {
        let mut u = Usage::default();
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
                "completion_tokens" => u.completion_tokens = n(m.next_value()?),
                "total_tokens" => u.total_tokens = n(m.next_value()?),
                "prompt_tokens_details" => u.cached_tokens = m.next_value::<CachedTokens>()?.0,
                _ => {
                    m.next_value::<Skip>()?;
                }
            }
        }
        Ok(u)
    }
}
/// `prompt_tokens_details`, reduced to its `cached_tokens` (absent or ill-typed => `None`).
struct CachedTokens(Option<u64>);
struct CachedV;
impl<'de> Visitor<'de> for CachedV {
    type Value = CachedTokens;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    other_scalars!(CachedTokens, CachedTokens(None));
    fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<CachedTokens, A::Error> {
        drain_seq(a).map(|()| CachedTokens(None))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<CachedTokens, A::Error> {
        let mut out = None;
        while let Some(k) = m.next_key::<String>()? {
            if k == "cached_tokens" {
                if let Scalar::U64(n) = m.next_value()? {
                    out = Some(n);
                }
            } else {
                m.next_value::<Skip>()?;
            }
        }
        Ok(CachedTokens(out))
    }
}
impl<'de> Deserialize<'de> for CachedTokens {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(CachedV)
    }
}
impl<'de> Deserialize<'de> for Usage {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UsageV)
    }
}

/// The outcome of [`walk`]. ANY visitor error that is not the abort sentinel, on well-formed
/// JSON, is `NotObject` (see [`walk`]) -- including a visitor's own typed failure, not just a
/// non-object body.
pub(crate) enum Walked {
    Done,
    /// The seed raised the caller's abort sentinel (an operation's early stop, e.g. embeddings'
    /// 257th `input` item).
    Aborted,
    NotJson,
    NotObject,
}

/// Walks `body` with `seed` (a `DeserializeSeed` over a top-level object). `abort` names the
/// custom error message an operation's own visitor raises to stop reading early; no wire input
/// can forge it because only that visitor ever creates it.
///
/// ANY error the seed raises on well-formed JSON that is not the `abort` sentinel is reported as
/// `Walked::NotObject` (the generic "body must be a JSON object"). A visitor that wants its own
/// specific refusal message must therefore NOT fail inside the walk: record the shape and judge
/// it afterwards, or raise the `abort` sentinel and map `Walked::Aborted`.
pub(crate) fn walk<S>(body: &[u8], seed: S, abort: Option<&str>) -> Walked
where
    S: for<'de> DeserializeSeed<'de, Value = ()>,
{
    let mut de = serde_json::Deserializer::from_slice(body);
    let r = seed.deserialize(&mut de).and_then(|()| de.end());
    match r {
        Ok(()) => Walked::Done,
        Err(e) if abort.is_some_and(|s| e.to_string().starts_with(s)) => Walked::Aborted,
        // A well-formed non-object (`[1]`, `5`) is a type error; malformed JSON is not.
        Err(e) if e.is_data() && serde_json::from_slice::<Skip>(body).is_ok() => Walked::NotObject,
        Err(_) => Walked::NotJson,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
    use std::fmt;

    /// Case-fold parser differential (G4b final review): Go-style upstreams match keys
    /// case-insensitively (Unicode simple folding) with last-wins. Any two top-level keys equal
    /// under folding are refused. Mutation: make `fold_key` the identity.
    #[test]
    fn keys_equal_under_case_folding_are_refused_at_the_top_level() {
        for raw in [
            r#"{"model":"a","MODEL":"b"}"#,
            r#"{"MODEL":"a","model":"b"}"#,
            r#"{"max_tokens":1,"Max_Tokens":9}"#,
            "{\"max_tokens\":1,\"MAX_TOKEN\u{17F}\":9}",
            "{\"mo\u{212A}\":1,\"mok\":2}",
            "{\"\u{17F}tream\":true,\"stream\":false}",
            "{\"Stream\":true,\"\u{17F}tream\":false}",
        ] {
            assert!(has_duplicate_top_level_key(raw.as_bytes()), "{raw}");
        }
        // positive controls: distinct names, and a mixed-case key with no folded twin
        assert!(!has_duplicate_top_level_key(
            br#"{"model":"a","Temperature":1,"max_tokens":2}"#
        ));
        assert!(!has_duplicate_top_level_key(
            "{\"mo\u{212A}\":1,\"model\":2}".as_bytes()
        ));
        // nested folded twins stay uninspected; /mcp shares the top-level fold
        assert!(!has_duplicate_top_level_key(br#"{"a":{"k":1,"K":2}}"#));
        assert!(has_duplicate_key_in_request_or_params(
            br#"{"id":1,"ID":2}"#
        ));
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

    /// A seed over a top-level object: records the keys it saw; the key "stop" raises `SENTINEL`.
    struct Keys(Vec<String>);
    const SENTINEL: &str = "test: stop key reached";
    impl<'de> DeserializeSeed<'de> for &mut Keys {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            struct V<'a>(&'a mut Keys);
            impl<'de> Visitor<'de> for V<'_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<(), A::Error> {
                    while let Some(k) = m.next_key::<String>()? {
                        m.next_value::<Skip>()?;
                        if k == "stop" {
                            return Err(serde::de::Error::custom(SENTINEL));
                        }
                        self.0 .0.push(k);
                    }
                    Ok(())
                }
            }
            d.deserialize_map(V(self))
        }
    }
    fn walked(body: &[u8], abort: Option<&str>) -> (&'static str, Vec<String>) {
        let mut k = Keys(vec![]);
        let tag = match walk(body, &mut k, abort) {
            Walked::Done => "done",
            Walked::Aborted => "aborted",
            Walked::NotJson => "not_json",
            Walked::NotObject => "not_object",
        };
        (tag, k.0)
    }

    #[test]
    fn walk_classifies_done_malformed_non_object_and_the_abort_sentinel() {
        assert_eq!(
            walked(br#"{"a":1,"b":[1,{"c":null}]}"#, None),
            ("done", vec!["a".into(), "b".into()])
        );
        for bad in [
            &b"{nope"[..],
            b"[1,",
            b"",
            b"{\"a\":1} x",
            b"{\"a\":\"\xff\"}",
        ] {
            assert_eq!(
                walked(bad, None).0,
                "not_json",
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        for bad in [&b"[1]"[..], b"5", b"\"s\"", b"null"] {
            assert_eq!(
                walked(bad, None).0,
                "not_object",
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        // the sentinel is honoured ONLY when the caller names it, and stops the walk early
        let body = br#"{"a":1,"stop":true,"after":2}"#;
        assert_eq!(walked(body, Some(SENTINEL)), ("aborted", vec!["a".into()]));
        assert_eq!(
            walked(body, None).0,
            "not_object",
            "abort = None: the same error is never `aborted` (a seed error on well-formed JSON is a data error)"
        );
        assert_eq!(walked(body, Some("a different sentinel")).0, "not_object");
        // an over-deep body is "not JSON" (the recursion limit), never a panic
        let deep = format!(r#"{{"a":{}{}}}"#, "[".repeat(200), "]".repeat(200));
        assert_eq!(walked(deep.as_bytes(), None).0, "not_json");
    }

    #[test]
    fn scalar_classifies_booleans_objects_and_everything_else() {
        struct S(Vec<Scalar>);
        impl<'de> Deserialize<'de> for S {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = S;
                    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                        f.write_str("a list")
                    }
                    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<S, A::Error> {
                        let mut v = vec![];
                        while let Some(x) = a.next_element::<Scalar>()? {
                            v.push(x);
                        }
                        Ok(S(v))
                    }
                }
                d.deserialize_seq(V)
            }
        }
        let S(v) =
            serde_json::from_str(r#"["s", 5, true, {"a":[1]}, null, 1.5, -1, [1]]"#).unwrap();
        let kinds: Vec<&str> = v
            .iter()
            .map(|s| match s {
                Scalar::Str(_) => "str",
                Scalar::U64(_) => "u64",
                Scalar::Bool(b) => {
                    if *b {
                        "true"
                    } else {
                        "false"
                    }
                }
                Scalar::Obj => "obj",
                Scalar::Other => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["str", "u64", "true", "obj", "other", "other", "other", "other"]
        );
    }

    #[test]
    fn usage_shape_keeps_the_well_typed_counts_and_drops_the_rest() {
        let u: Usage = serde_json::from_str(
            r#"{"prompt_tokens":3,"completion_tokens":"x","total_tokens":7,"details":{"a":[1]}}"#,
        )
        .unwrap();
        assert_eq!(
            u,
            Usage {
                prompt_tokens: Some(3),
                completion_tokens: None,
                total_tokens: Some(7),
                ..Default::default()
            }
        );
        for none in ["5", "\"x\"", "[1]", "true"] {
            assert_eq!(
                serde_json::from_str::<Usage>(none).unwrap(),
                Usage::default(),
                "{none}"
            );
        }
    }
}

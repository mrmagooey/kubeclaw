//! Strict input for the admin REST surface (docs/specs/2026-12-06-v2-api-consistency.md conventions 4 and 5): the extractors that turn
//! every rejection into the JSON error body, and that refuse what they do not know.
//!
//! - [`StrictQuery`]: an unknown query parameter is `400 unknown_parameter`, a repeated one `400 duplicate_parameter`, a missing
//!   required one `400 missing_parameter`, an unparsable one `400 invalid_<name>`; all with `field`. The target struct must carry
//!   `#[serde(deny_unknown_fields)]`; paging parameters are plain `limit` and `cursor` fields of that struct (flatten does not combine
//!   with `deny_unknown_fields`), handed to [`PageQuery`] by [`StrictPage::page`].
//! - [`StrictJson`]: an unknown body field is `400 unknown_field`, a missing one `400 missing_field`, a malformed document
//!   `400 invalid_json`, a wrong type `400 invalid_body`, a missing content type `400 invalid_content_type`; with `field` where one input
//!   is at fault. The body struct must carry `#[serde(deny_unknown_fields)]`. Messages are fixed text and never echo a value.
//! - [`AdminPath`]: a path parameter that does not parse (a malformed id) is `400 invalid_<name>` with `field` (the route's actual
//!   parameter name), as JSON.
//! - An oversized body is `413 body_too_large` (the default 2 MiB extractor limit), a non-JSON content type `400 invalid_content_type`.
//!
//! Routes of a later cycle take these three in place of `AdminQuery`, `AdminJson` and `Path`.

use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap};
use serde::de::DeserializeOwned;

use super::error::AdminError;
use super::pagination::PageQuery;

/// The request-body fields whose value is a document of the caller's own, so that its keys are not ours to refuse (dotted from the body
/// root, matched by the last segment): a JSON Schema, a tool's arguments and resources, an exec tool's paths, a capability's hook configuration and tool pins and descriptions, a channel instance's configuration. Every other object of
/// every body refuses an unknown key (convention 5); `tests/api_conventions.rs` injects one at every level except these, and
/// `docs/ADMIN-API.md` names each.
pub const OPEN_BODY_FIELDS: &[&str] = &[
    "args_json_schema",
    "arguments",
    "config",
    "descriptions",
    "hook_config",
    "paths",
    "pins",
    "resources",
];

/// A `DELETE` of something that does not exist answers `204` like a real one (a hard-deleted row cannot be told from one that never
/// existed), so a typo would be silent: it is logged at `info` with the route template and the name (through [`echoable`]), never
/// audited.
pub(crate) fn log_absent_delete(route: &str, name: &str) {
    tracing::info!(route, name = %echoable(name), "DELETE of a target that does not exist (answered 204, nothing deleted)");
}

/// A name fit to echo in an error: the parameter or field name the caller sent, never a value.
pub(crate) fn echoable(name: &str) -> String {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']'));
    if ok {
        name.to_string()
    } else {
        "(invalid name)".to_string()
    }
}

/// The name in the first backtick pair of a serde message (`unknown field `x`, expected ...`).
fn quoted(msg: &str) -> Option<&str> {
    msg.split_once('`')?.1.split_once('`').map(|(name, _)| name)
}

/// `a.b` + `c` -> `a.b.c`; the root path (`.`) contributes nothing.
fn join_path(path: &str, name: &str) -> String {
    if path.is_empty() || path == "." {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

/// Which input a serde error message is about.
#[derive(Debug, PartialEq, Eq)]
enum Fault {
    Unknown(String),
    Missing(String),
    Duplicate(String),
    Invalid,
}

fn classify(msg: &str) -> Fault {
    let name = || quoted(msg).map(str::to_string).unwrap_or_default();
    if msg.starts_with("unknown field") {
        Fault::Unknown(name())
    } else if msg.starts_with("missing field") {
        Fault::Missing(name())
    } else if msg.starts_with("duplicate field") {
        Fault::Duplicate(name())
    } else {
        Fault::Invalid
    }
}

/// The names serde lists after `expected` (`unknown field `x`, expected one of `a`, `b``; `expected `a`` for one field; none for an empty
/// struct). Parsed from serde's message text: `expected_names_parse_serdes_real_messages` pins the wording against the real errors.
#[cfg(any(test, feature = "test-hooks"))]
fn expected_names(msg: &str) -> Vec<String> {
    let tail = msg.split_once("expected").map_or("", |(_, t)| t);
    tail.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// Test builds: the names the strict query struct takes, for the `x-kubeclaw-expected-parameters` header.
#[cfg(any(test, feature = "test-hooks"))]
fn with_expected(e: AdminError, msg: &str) -> AdminError {
    e.with_expected_parameters(expected_names(msg))
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn with_expected(e: AdminError, _msg: &str) -> AdminError {
    e
}

/// The 400 for a query string that does not deserialize into the route's parameters.
fn query_error(path: &str, msg: &str) -> AdminError {
    match classify(msg) {
        Fault::Unknown(n) => with_expected(
            AdminError::bad_request(
                "unknown_parameter",
                "the request has a parameter this route does not take",
            )
            .with_field(echoable(&n)),
            msg,
        ),
        Fault::Missing(n) => {
            AdminError::bad_request("missing_parameter", "a required parameter is missing")
                .with_field(echoable(&n))
        }
        Fault::Duplicate(n) => AdminError::bad_request(
            "duplicate_parameter",
            "a parameter was given more than once",
        )
        .with_field(echoable(&n)),
        Fault::Invalid if path != "." && !path.is_empty() => {
            let f = echoable(path);
            AdminError::bad_request(format!("invalid_{f}"), "a parameter has an invalid value")
                .with_field(f)
        }
        Fault::Invalid => AdminError::bad_request("invalid_query", "the query string is not valid"),
    }
}

/// The 400 for a JSON document that is well formed but does not match the route's body.
fn body_error(path: &str, msg: &str) -> AdminError {
    match classify(msg) {
        Fault::Unknown(n) => {
            // The path of an unknown field already ends in its name (serde_path_to_error records the key it was reading).
            let f = if path.rsplit('.').next() == Some(n.as_str()) {
                echoable(path)
            } else {
                echoable(&join_path(path, &n))
            };
            AdminError::bad_request(
                "unknown_field",
                "the request has a field this route does not take",
            )
            .with_field(f)
        }
        Fault::Missing(n) => {
            let f = echoable(&join_path(path, &n));
            AdminError::bad_request("missing_field", "a required field is missing").with_field(f)
        }
        Fault::Duplicate(n) => {
            let f = echoable(&join_path(path, &n));
            AdminError::bad_request("invalid_body", "a field appears more than once").with_field(f)
        }
        Fault::Invalid if path != "." && !path.is_empty() => {
            let f = echoable(path);
            AdminError::bad_request("invalid_body", "a field has an invalid value").with_field(f)
        }
        Fault::Invalid => AdminError::bad_request(
            "invalid_body",
            "the request body does not match the expected shape",
        ),
    }
}

/// A query string parsed strictly into `T` (see the module comment).
pub(crate) struct StrictQuery<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequestParts<S> for StrictQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parse_query_str(parts.uri.query()).map(StrictQuery)
    }
}

/// A raw query string parsed strictly into `T`, for the handlers that must run their own gate (a disabled feature, a refused
/// principal) before a malformed query is reported.
pub(crate) fn parse_query_str<T: DeserializeOwned>(raw: Option<&str>) -> Result<T, AdminError> {
    let de =
        serde_urlencoded::Deserializer::new(form_urlencoded::parse(raw.unwrap_or("").as_bytes()));
    serde_path_to_error::deserialize(de)
        .map_err(|e| query_error(&e.path().to_string(), &e.inner().to_string()))
}

/// The body of a route that takes none (an action on the path, a PUT whose value is the path): a non-empty body is
/// `400 unexpected_body`, as strict as an unknown field. Declare it last, after the route's other extractors.
pub(crate) struct NoBody;

#[axum::async_trait]
impl<S: Send + Sync> FromRequest<S> for NoBody {
    type Rejection = AdminError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|e| {
                if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                    too_large()
                } else {
                    AdminError::bad_request("invalid_body", "the request body could not be read")
                }
            })?;
        if bytes.is_empty() {
            Ok(NoBody)
        } else {
            Err(AdminError::bad_request(
                "unexpected_body",
                "this route takes no request body",
            ))
        }
    }
}

/// The query of a route that takes no parameters: any parameter is `400 unknown_parameter`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoParams {}

/// The whole query of a list that takes only `limit` and `cursor`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageParams {
    limit: Option<u32>,
    cursor: Option<String>,
}

/// A route's own query struct that carries `limit` and `cursor`.
pub(crate) trait StrictPage {
    fn page(&self) -> PageQuery;
}

/// Implements [`StrictPage`] for a query struct with `limit: Option<u32>` and `cursor: Option<String>` fields.
macro_rules! strict_page {
    ($t:ty) => {
        impl $crate::admin::strict::StrictPage for $t {
            fn page(&self) -> $crate::admin::pagination::PageQuery {
                $crate::admin::pagination::PageQuery {
                    limit: self.limit,
                    cursor: self.cursor.clone(),
                }
            }
        }
    };
}
pub(crate) use strict_page;
strict_page!(PageParams);

/// Whether the headers announce a JSON body (`application/json` or any `+json` type).
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|m| m.trim().to_ascii_lowercase())
        .is_some_and(|m| m == "application/json" || m.ends_with("+json"))
}

/// A JSON body parsed strictly into `T` (see the module comment).
pub(crate) struct StrictJson<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequest<S> for StrictJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = AdminError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let headers = req.headers().clone();
        if !is_json(&headers) {
            return Err(content_type_error());
        }
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|e| {
                if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                    too_large()
                } else {
                    AdminError::bad_request("invalid_body", "the request body could not be read")
                }
            })?;
        parse_json_slice(&bytes).map(StrictJson)
    }
}

fn content_type_error() -> AdminError {
    AdminError::bad_request(
        "invalid_content_type",
        "the request needs a `Content-Type: application/json` header",
    )
}

/// A JSON document parsed strictly into `T` (the body of [`StrictJson`]).
fn parse_json_slice<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, AdminError> {
    let de = &mut serde_json::Deserializer::from_slice(bytes);
    serde_path_to_error::deserialize(de).map_err(|e| {
        if e.inner().is_syntax() || e.inner().is_eof() {
            AdminError::bad_request("invalid_json", "the request body is not valid JSON")
        } else {
            body_error(&e.path().to_string(), &e.inner().to_string())
        }
    })
}

/// A body already read (a handler that gates before it parses) checked and parsed as [`StrictJson`] would.
pub(crate) fn parse_json_bytes<T: DeserializeOwned>(
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<T, AdminError> {
    if !is_json(headers) {
        return Err(content_type_error());
    }
    parse_json_slice(bytes)
}

/// [`StrictJson`] for a body that is optional: an absent or empty body (with or without a content type) yields `T::default()`; a
/// present body is parsed exactly as `StrictJson` would, so a malformed one is still a 400.
pub(crate) struct OptionalStrictJson<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequest<S> for OptionalStrictJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default,
{
    type Rejection = AdminError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = req.into_parts();
        let bytes =
            axum::body::Bytes::from_request(Request::from_parts(parts.clone(), body), state)
                .await
                .map_err(|e| {
                    if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                        too_large()
                    } else {
                        AdminError::bad_request(
                            "invalid_body",
                            "the request body could not be read",
                        )
                    }
                })?;
        if bytes.is_empty() {
            return Ok(Self(T::default()));
        }
        let req = Request::from_parts(parts, axum::body::Body::from(bytes));
        StrictJson::<T>::from_request(req, state)
            .await
            .map(|StrictJson(v)| Self(v))
    }
}

fn too_large() -> AdminError {
    AdminError::new(
        axum::http::StatusCode::PAYLOAD_TOO_LARGE,
        "body_too_large",
        "the request body is larger than this route accepts",
    )
}

/// The name of the route's path parameter that failed: the one at `index`, else the one whose value is `value` ("id" when it cannot be
/// told).
async fn param_name<S: Send + Sync>(
    parts: &mut Parts,
    state: &S,
    index: Option<usize>,
    value: Option<&str>,
) -> String {
    let Ok(raw) = axum::extract::RawPathParams::from_request_parts(parts, state).await else {
        return "id".to_string();
    };
    let named = match (index, value) {
        (Some(i), _) => raw.iter().nth(i),
        (None, Some(v)) => raw.iter().find(|(_, x)| *x == v),
        (None, None) => raw.iter().next(),
    };
    named.map_or_else(|| "id".to_string(), |(k, _)| k.to_string())
}

/// A JSON value (a body that is validated as a document) parsed strictly into `T`: an unknown or a missing field is
/// `unknown_field` / `missing_field`, any other mismatch is `400 code` with `field` the path of the value at fault.
pub(crate) fn from_value_as<T: DeserializeOwned>(
    code: &'static str,
    v: &serde_json::Value,
) -> Result<T, AdminError> {
    serde_path_to_error::deserialize(v).map_err(|e| {
        let (path, msg) = (e.path().to_string(), e.inner().to_string());
        match classify(&msg) {
            Fault::Invalid if path != "." && !path.is_empty() => {
                let f = echoable(&path);
                AdminError::bad_request(code, "a field has an invalid value").with_field(f)
            }
            Fault::Invalid => {
                AdminError::bad_request(code, "the document does not match the expected shape")
            }
            _ => body_error(&path, &msg),
        }
    })
}

/// A parameter whose type reports its own error (a UUID) names no key: by the naming rule of the routes (a server id is `:id` or
/// `:<x>_id`) the first such parameter that is not a UUID is the one at fault.
async fn failing_id<S: Send + Sync>(parts: &mut Parts, state: &S) -> String {
    let Ok(raw) = axum::extract::RawPathParams::from_request_parts(parts, state).await else {
        return "id".to_string();
    };
    raw.iter()
        .find(|(k, v)| (*k == "id" || k.ends_with("_id")) && uuid::Uuid::parse_str(v).is_err())
        .or_else(|| raw.iter().next())
        .map_or_else(|| "id".to_string(), |(k, _)| k.to_string())
}

/// A path parameter parsed into `T` (a UUID, usually); a value that does not parse is `400 invalid_<name>` as JSON.
pub(crate) struct AdminPath<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequestParts<S> for AdminPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::path::ErrorKind;
        use axum::extract::rejection::PathRejection;
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(v)) => Ok(AdminPath(v)),
            Err(PathRejection::FailedToDeserializePathParams(e)) => {
                // A scalar or a tuple fails without its key: the route's own name of the parameter at that position is at fault.
                let key = match e.kind() {
                    ErrorKind::ParseErrorAtKey { key, .. }
                    | ErrorKind::InvalidUtf8InPathParam { key } => key.clone(),
                    ErrorKind::ParseErrorAtIndex { index, .. } => {
                        param_name(parts, state, Some(*index), None).await
                    }
                    ErrorKind::ParseError { value, .. } => {
                        param_name(parts, state, None, Some(value)).await
                    }
                    ErrorKind::Message(_) => failing_id(parts, state).await,
                    _ => param_name(parts, state, None, None).await,
                };
                let f = echoable(&key);
                Err(AdminError::bad_request(
                    format!("invalid_{f}"),
                    "a path parameter is not a valid value",
                )
                .with_field(f))
            }
            Err(_) => Err(AdminError::internal()),
        }
    }
}

#[cfg(test)]
mod tests {
    /// A struct with several fields, then one with a single field, then an empty one: the real serde error of an unknown parameter
    /// must parse to exactly the fields. A serde upgrade that rewords the message fails here, not silently in the probe test.
    #[test]
    fn expected_names_parse_serdes_real_messages() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Several {
            alpha: Option<String>,
            beta_two: Option<String>,
            gamma: Option<u32>,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct One {
            only: Option<String>,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Empty {}
        fn message<T: serde::de::DeserializeOwned>() -> String {
            let de = serde_urlencoded::Deserializer::new(form_urlencoded::parse(b"zz_unknown=1"));
            serde_path_to_error::deserialize::<_, T>(de)
                .err()
                .expect("an unknown parameter is refused")
                .inner()
                .to_string()
        }
        let several = expected_names(&message::<Several>());
        assert!(
            !several.is_empty(),
            "serde's wording changed: {}",
            message::<Several>()
        );
        assert_eq!(several, ["alpha", "beta_two", "gamma"]);
        assert_eq!(expected_names(&message::<One>()), ["only"]);
        assert!(expected_names(&message::<Empty>()).is_empty());
    }

    /// Types under `admin/` that derive `Deserialize` without `deny_unknown_fields`, and why each is allowed: none is a request body or a
    /// query struct (those must refuse what they do not know; convention 5).
    const OPEN_BY_DESIGN: &[(&str, &str)] = &[(
        "PageQuery",
        "the paging pair `StrictPage::page` builds; never deserialized from a request itself",
    )];

    #[test]
    fn every_deserialize_struct_of_the_admin_surface_refuses_unknown_fields() {
        let derive = regex::Regex::new(
            r"(?s)#\[derive\([^)]*\bDeserialize\b[^)]*\)\]((?:\s*#\[[^\]]*\])*)\s*(?:pub(?:\([a-z]+\))?\s+)?struct\s+(\w+)",
        )
        .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
        let mut seen = 0;
        let mut open = Vec::new();
        for (file, src) in crate::source_scan::production_sources(&root) {
            for c in derive.captures_iter(&src) {
                seen += 1;
                let (attrs, name) = (&c[1], &c[2]);
                if !attrs.contains("deny_unknown_fields")
                    && !OPEN_BY_DESIGN.iter().any(|(n, _)| *n == name)
                {
                    open.push(format!("{file}: {name}"));
                }
            }
        }
        assert!(seen > 40, "the scan found only {seen} structs");
        assert!(
            open.is_empty(),
            "Deserialize structs without #[serde(deny_unknown_fields)] (add it, or list the type in OPEN_BY_DESIGN with the reason): {open:#?}"
        );
    }

    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Q {
        user: Option<String>,
        limit: Option<u32>,
        active: Option<bool>,
    }

    fn parse(raw: &str) -> Result<Q, AdminError> {
        let de = serde_urlencoded::Deserializer::new(form_urlencoded::parse(raw.as_bytes()));
        serde_path_to_error::deserialize(de)
            .map_err(|e| query_error(&e.path().to_string(), &e.inner().to_string()))
    }

    fn shape(e: AdminError) -> (u16, String, Option<String>) {
        (e.status.as_u16(), e.code, e.field)
    }

    #[test]
    fn a_known_query_parses() {
        let q = parse("user=ann&limit=5&active=true").unwrap();
        assert_eq!(
            (q.user.as_deref(), q.limit, q.active),
            (Some("ann"), Some(5), Some(true))
        );
        assert!(parse("").is_ok());
    }

    #[test]
    fn an_unknown_parameter_names_itself() {
        let e = parse("user=ann&staus=pending").unwrap_err();
        assert_eq!(
            shape(e),
            (400, "unknown_parameter".into(), Some("staus".into()))
        );
    }

    #[test]
    fn a_bad_value_is_invalid_with_the_parameter_name_and_never_echoes_it() {
        let e = parse("limit=lots").unwrap_err();
        assert!(!e.message.contains("lots"));
        assert_eq!(
            shape(e),
            (400, "invalid_limit".into(), Some("limit".into()))
        );
        let e = parse("active=maybe").unwrap_err();
        assert_eq!(
            shape(e),
            (400, "invalid_active".into(), Some("active".into()))
        );
    }

    #[test]
    fn a_repeated_parameter_is_refused() {
        let e = parse("user=a&user=b").unwrap_err();
        assert_eq!(
            shape(e),
            (400, "duplicate_parameter".into(), Some("user".into()))
        );
    }

    #[test]
    fn body_faults_are_told_apart() {
        let e = body_error(
            ".",
            "unknown field `aprovals`, expected one of `name`, `approvals`",
        );
        assert_eq!(
            shape(e),
            (400, "unknown_field".into(), Some("aprovals".into()))
        );
        let e = body_error("scope", "unknown field `x`, expected `a`");
        assert_eq!(shape(e).2.as_deref(), Some("scope.x"));
        let e = body_error("scope.x", "unknown field `x`, expected `a`");
        assert_eq!(shape(e).2.as_deref(), Some("scope.x"));
        let e = body_error("zzz", "unknown field `zzz`, expected `a`");
        assert_eq!(shape(e).2.as_deref(), Some("zzz"));
        let e = body_error(".", "missing field `reason`");
        assert_eq!(
            shape(e),
            (400, "missing_field".into(), Some("reason".into()))
        );
        let e = body_error("scopes[0]", "invalid type: integer `3`, expected a string");
        assert_eq!(
            shape(e),
            (400, "invalid_body".into(), Some("scopes[0]".into()))
        );
    }

    /// The classification reads serde's own messages, so these use the REAL errors: a serde upgrade that rewords them fails here.
    #[test]
    fn real_serde_errors_are_classified() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct B {
            #[allow(dead_code)]
            name: String,
        }
        let de = &mut serde_json::Deserializer::from_slice(br#"{"name": "x", "zzz": 1}"#);
        let e = serde_path_to_error::deserialize::<_, B>(de).unwrap_err();
        assert_eq!(
            shape(body_error(&e.path().to_string(), &e.inner().to_string())),
            (400, "unknown_field".into(), Some("zzz".into()))
        );
        let de = &mut serde_json::Deserializer::from_slice(br#"{"zzz": 1}"#);
        let e = serde_path_to_error::deserialize::<_, B>(de).unwrap_err();
        // Serde reports the unknown field first for a document that has one; a missing one alone is its own code.
        assert_eq!(
            shape(body_error(&e.path().to_string(), &e.inner().to_string())).1,
            "unknown_field"
        );
        let de = &mut serde_json::Deserializer::from_slice(b"{}");
        let e = serde_path_to_error::deserialize::<_, B>(de).unwrap_err();
        assert_eq!(
            shape(body_error(&e.path().to_string(), &e.inner().to_string())),
            (400, "missing_field".into(), Some("name".into()))
        );
        let de = &mut serde_json::Deserializer::from_slice(br#"{"name": 3}"#);
        let e = serde_path_to_error::deserialize::<_, B>(de).unwrap_err();
        assert_eq!(
            shape(body_error(&e.path().to_string(), &e.inner().to_string())),
            (400, "invalid_body".into(), Some("name".into()))
        );
        // The query side, with the real urlencoded errors.
        for (raw, want) in [
            ("user=a&zzz=1", ("unknown_parameter", "zzz")),
            ("limit=1&limit=2", ("duplicate_parameter", "limit")),
        ] {
            let e = parse(raw).unwrap_err();
            assert_eq!(shape(e), (400, want.0.into(), Some(want.1.into())), "{raw}");
        }
    }

    async fn answer(
        router: axum::Router,
        req: axum::http::Request<axum::body::Body>,
    ) -> (u16, serde_json::Value) {
        use tower::ServiceExt;
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn a_malformed_path_parameter_names_its_own_key() {
        let app = axum::Router::new().route(
            "/things/:turn_id",
            axum::routing::get(|AdminPath(_): AdminPath<uuid::Uuid>| async {}),
        );
        let req = |p: &str| {
            axum::http::Request::builder()
                .uri(p)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let (status, v) = answer(app.clone(), req("/things/nope")).await;
        assert_eq!(
            (status, v["code"].as_str(), v["field"].as_str()),
            (400, Some("invalid_turn_id"), Some("turn_id"))
        );
        let (status, _) = answer(app, req("/things/00000000-0000-0000-0000-000000000001")).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn the_body_extractor_answers_content_type_size_and_syntax_with_the_envelope() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct B {
            #[allow(dead_code)]
            name: String,
        }
        let app = axum::Router::new().route(
            "/b",
            axum::routing::post(|StrictJson(_): StrictJson<B>| async {}),
        );
        let post = |ct: Option<&str>, body: Vec<u8>| {
            let mut b = axum::http::Request::builder().method("POST").uri("/b");
            if let Some(ct) = ct {
                b = b.header("content-type", ct);
            }
            b.body(axum::body::Body::from(body)).unwrap()
        };
        let (status, v) = answer(app.clone(), post(Some("text/plain"), b"{}".to_vec())).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (400, Some("invalid_content_type"))
        );
        let (status, v) = answer(app.clone(), post(None, b"{}".to_vec())).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (400, Some("invalid_content_type"))
        );
        let (status, v) = answer(
            app.clone(),
            post(Some("application/json"), b"{nope".to_vec()),
        )
        .await;
        assert_eq!((status, v["code"].as_str()), (400, Some("invalid_json")));
        let big = format!(r#"{{"name": "{}"}}"#, "x".repeat(3 << 20)).into_bytes();
        let (status, v) = answer(app, post(Some("application/json"), big)).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (413, Some("body_too_large")),
            "{v}"
        );
        assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()));
    }

    #[test]
    fn only_json_content_types_pass() {
        let mut h = HeaderMap::new();
        assert!(!is_json(&h));
        h.insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        assert!(is_json(&h));
        h.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(!is_json(&h));
    }

    async fn path_status(path: &str) -> (u16, serde_json::Value) {
        use axum::body::Body;
        use axum::routing::get;
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route(
                "/u/:username/k/:id",
                get(|AdminPath((_, _)): AdminPath<(String, uuid::Uuid)>| async { "ok" }),
            )
            .route(
                "/s/:name",
                get(|AdminPath(_): AdminPath<uuid::Uuid>| async { "ok" }),
            );
        let resp = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn a_malformed_path_parameter_names_the_parameter_that_failed() {
        let (s, v) = path_status("/u/alice/k/not-a-uuid").await;
        assert_eq!(
            (s, v["code"].as_str(), v["field"].as_str()),
            (400, Some("invalid_id"), Some("id")),
            "{v}"
        );
        let (s, v) = path_status("/s/not-a-uuid").await;
        assert_eq!(
            (s, v["code"].as_str(), v["field"].as_str()),
            (400, Some("invalid_name"), Some("name")),
            "{v}"
        );
        let (s, _) = path_status("/u/alice/k/00000000-0000-0000-0000-000000000001").await;
        assert_eq!(s, 200);
    }
}

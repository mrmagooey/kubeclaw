//! The machine-readable reference of the admin listener (docs/specs/2026-12-06-v2-api-consistency.md convention 12, decision O9).
//!
//! - [`RouteDoc`]: what one (method, route template) declares, written next to its handler (`pub(crate) fn api() -> Vec<RouteDoc>` of
//!   each route module): summary, tag, query parameters, request body, success responses, route-specific error codes and, for a stream,
//!   its events. Shared objects are COMPONENT schemas written once in [`components`]; the constructors are in [`schema`].
//! - [`document`]: the OpenAPI 3.1 document, assembled from `route_table()` (paths, methods, access class) and the declarations.
//!   `GET /v1/openapi.json` serves it and `docs/openapi.json` pins it (`tests/docs_openapi.rs`).
//! - [`check`] (tests and the `test-hooks` feature only): the layer that sends every request and response of the in-process router
//!   through a validator against the declared schemas, so a handler that drifts from its declaration fails its own test.
//!
//! How to declare a route (the worked example is `session_routes::api`): `doc("GET", "/v1/x", "One line.", "tag")`, then
//! `.paged()` / `.query(name, schema)`, `.body(schema)`, `.ok(status, schema)` / `.no_content(status)` / `.sse(snapshot, events)` and
//! `.errors(&[codes])` for the codes beyond the generic ones of its access class (every code must be registered in `admin/codes.rs`).

use std::sync::OnceLock;

use serde_json::Value;

mod assemble;
#[cfg(any(test, feature = "test-hooks"))]
pub mod check;
pub mod components;
mod components_admin;
mod declared;
pub(crate) mod enums;
pub mod schema;
mod serve;

pub use declared::declared;
pub(crate) use serve::routes;

/// One declared query parameter or header.
#[derive(Debug, Clone)]
pub struct Param {
    pub name: &'static str,
    pub schema: Value,
    pub required: bool,
    pub doc: &'static str,
    /// Set by [`RouteDoc::deprecate_param`]: `"since 0.x: use ..."`.
    pub deprecated: Option<&'static str>,
}

/// What a declared status answers.
#[derive(Debug, Clone)]
pub enum Resp {
    /// A JSON body matching the schema.
    Json(Value),
    /// No body.
    NoContent,
    /// A `text/plain` body with exactly this text (the probes).
    Text(&'static str),
    /// `text/event-stream`; the frames are described by [`RouteDoc::events`].
    Events,
    /// `application/x-ndjson`: one JSON document per line, each matching the schema (the audit export).
    Ndjson(Value),
    /// `application/octet-stream`: raw bytes (an export's content), not inspected by the traffic check.
    Binary,
}

/// The declaration of one route.
#[derive(Debug, Clone)]
pub struct RouteDoc {
    pub method: &'static str,
    pub path: &'static str,
    pub summary: &'static str,
    pub tag: &'static str,
    pub query: Vec<Param>,
    pub headers: Vec<Param>,
    pub body: Option<Value>,
    pub paged: bool,
    pub responses: Vec<(u16, Resp)>,
    pub errors: &'static [&'static str],
    /// Stream frames: (event name, payload schema).
    pub events: Vec<(&'static str, Value)>,
    /// A route a client reaches without a credential declares it here when the table does not (probes outside the table).
    pub probe: bool,
    /// Set by [`RouteDoc::deprecated`]: `"since 0.x: use ..."`. Emitted as `deprecated: true` (docs/API-COMPATIBILITY.md).
    pub deprecated: Option<&'static str>,
}

/// Starts the declaration of `method path`.
pub fn doc(
    method: &'static str,
    path: &'static str,
    summary: &'static str,
    tag: &'static str,
) -> RouteDoc {
    RouteDoc {
        method,
        path,
        summary,
        tag,
        query: Vec::new(),
        headers: Vec::new(),
        body: None,
        paged: false,
        responses: Vec::new(),
        errors: &[],
        events: Vec::new(),
        probe: false,
        deprecated: None,
    }
}

impl RouteDoc {
    /// An optional query parameter.
    pub fn query(mut self, name: &'static str, schema: Value, doc: &'static str) -> Self {
        self.query.push(Param {
            name,
            schema,
            required: false,
            doc,
            deprecated: None,
        });
        self
    }

    /// A required query parameter.
    pub fn query_required(mut self, name: &'static str, schema: Value, doc: &'static str) -> Self {
        self.query.push(Param {
            name,
            schema,
            required: true,
            doc,
            deprecated: None,
        });
        self
    }

    /// `limit` and `cursor` (convention 6).
    pub fn paged(mut self) -> Self {
        self.paged = true;
        self.query.push(Param {
            name: "limit",
            schema: schema::int_range(1, 500),
            required: false,
            doc: "Page size, 1 to 500 (default 100).",
            deprecated: None,
        });
        self.query.push(Param {
            name: "cursor",
            schema: schema::string(),
            required: false,
            doc: "The `next_cursor` of the previous page.",
            deprecated: None,
        });
        self
    }

    /// An optional request header.
    pub fn header(mut self, name: &'static str, schema: Value, doc: &'static str) -> Self {
        self.headers.push(Param {
            name,
            schema,
            required: false,
            doc,
            deprecated: None,
        });
        self
    }

    /// The JSON request body.
    pub fn body(mut self, schema: Value) -> Self {
        self.body = Some(schema);
        self
    }

    /// A JSON success response.
    pub fn ok(mut self, status: u16, schema: Value) -> Self {
        self.responses.push((status, Resp::Json(schema)));
        self
    }

    /// A success without a body.
    pub fn no_content(mut self, status: u16) -> Self {
        self.responses.push((status, Resp::NoContent));
        self
    }

    /// The route-specific error codes (beyond the generic ones of its access class).
    pub fn errors(mut self, codes: &'static [&'static str]) -> Self {
        self.errors = codes;
        self
    }

    /// A server-sent-events response on the one protocol of `admin::sse`: `snapshot` carries `snapshot`; `events` are the route's own
    /// data frames. `reset` and `session_expired` are added.
    pub fn sse(mut self, snapshot: Value, events: Vec<(&'static str, Value)>) -> Self {
        self.responses.push((200, Resp::Events));
        self.events.push(("snapshot", snapshot));
        self.events.extend(events);
        self.events.push(("reset", schema::r("ResetPayload")));
        self.events.push(("session_expired", schema::obj(vec![])));
        self
    }

    /// A streamed `application/x-ndjson` success whose every line matches `row`.
    pub fn ok_ndjson(mut self, status: u16, row: Value) -> Self {
        self.responses.push((status, Resp::Ndjson(row)));
        self
    }

    /// A raw `application/octet-stream` success (a file's bytes).
    pub fn ok_binary(mut self, status: u16) -> Self {
        self.responses.push((status, Resp::Binary));
        self
    }

    /// A `text/plain` success with exactly this body.
    pub fn ok_text(mut self, status: u16, text: &'static str) -> Self {
        self.responses.push((status, Resp::Text(text)));
        self
    }

    /// Marks the whole operation deprecated (`note` is `"since 0.x: use ..."`). A `/v1` removal or incompatible change needs one minor
    /// release in which the old form still works and says so here, in the CHANGELOG and in the reference (docs/API-COMPATIBILITY.md).
    pub fn deprecated(mut self, note: &'static str) -> Self {
        self.deprecated = Some(note);
        self
    }

    /// Marks one declared query parameter or header deprecated. Panics for a name the route does not declare (a declaration bug).
    pub fn deprecate_param(mut self, name: &str, note: &'static str) -> Self {
        let p = self
            .query
            .iter_mut()
            .chain(self.headers.iter_mut())
            .find(|p| p.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "{} {} declares no parameter `{name}`",
                    self.method, self.path
                )
            });
        p.deprecated = Some(note);
        self
    }

    /// Marks a probe the table does not list.
    pub fn probe(mut self) -> Self {
        self.probe = true;
        self
    }

    /// `/v1` is stable, everything else may change between minor versions.
    pub fn stability(&self) -> &'static str {
        if self.path.starts_with("/v1/") {
            "stable"
        } else {
            "may-change"
        }
    }
}

/// The routes of the table without a declaration (the test pins that there are none).
pub fn undeclared() -> Vec<(String, String)> {
    let docs = declared();
    super::route_table()
        .into_iter()
        .filter(|s| {
            !docs
                .iter()
                .any(|d| d.method == s.method.as_str() && d.path == s.path)
        })
        .map(|s| (s.method.to_string(), s.path.to_string()))
        .collect()
}

/// The declaration of `method path`, if any.
pub fn find(method: &str, path: &str) -> Option<&'static RouteDoc> {
    declared()
        .iter()
        .find(|d| d.method == method && d.path == path)
}

/// The OpenAPI document (built once).
pub fn document() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(assemble::build)
}

/// The path template in OpenAPI form: `:id` becomes `{id}`.
pub fn openapi_path(template: &str) -> String {
    template
        .split('/')
        .map(|seg| match seg.strip_prefix(':') {
            Some(name) => format!("{{{name}}}"),
            None => seg.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

const ENVELOPE: &[&str] = &[
    "not_found",
    "method_not_allowed",
    "request_timeout",
    "internal_error",
    "service_unavailable",
    "rate_limited",
    "unexpected_conflict",
    "bad_gateway",
    "gateway_timeout",
];
const AUTH: &[&str] = &["unauthorized", "forbidden", "key_scope"];
const PAGED: &[&str] = &["invalid_limit", "invalid_cursor"];
const BODY: &[&str] = &[
    "body_too_large",
    "unsupported_media_type",
    "unknown_field",
    "missing_field",
    "invalid_json",
    "invalid_body",
    "invalid_content_type",
    "invalid_request",
];
const NO_BODY: &[&str] = &["unexpected_body"];

/// Every error code the route may answer. The generic ones only where they can occur: `unknown_parameter` everywhere; the other query
/// codes where the route declares parameters (`missing_parameter` where one is required); the paging codes on paged routes; the body
/// codes on body routes; `unexpected_body` on a bodiless route that is not a `GET`; the authentication codes unless the route is public.
/// Then the codes of the inputs (a declared query parameter or path parameter `x` may answer `invalid_x`: `invalid_id` needs an `:id`)
/// and the route's own.
pub fn codes_for(d: &RouteDoc, public: bool) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = ENVELOPE.to_vec();
    if !public {
        out.extend(AUTH);
    }
    out.push("unknown_parameter");
    if !d.query.is_empty() {
        out.extend(["duplicate_parameter", "invalid_query"]);
    }
    if d.query.iter().any(|p| p.required) {
        out.push("missing_parameter");
    }
    if d.paged {
        out.extend(PAGED);
    }
    if d.body.is_some() {
        out.extend(BODY);
    } else if d.method != "GET" {
        out.extend(NO_BODY);
    }
    out.extend(d.errors);
    let params = d
        .path
        .split('/')
        .filter_map(|s| s.strip_prefix(':'))
        .chain(d.query.iter().map(|p| p.name));
    for name in params {
        if let Some(spec) = super::codes::CODES
            .iter()
            .find(|c| c.code == format!("invalid_{name}"))
        {
            out.push(spec.code);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The access class of a declared route (`Public` for a probe outside the table); built once from the route table.
pub(crate) fn access_of(d: &RouteDoc) -> Option<super::access::Access> {
    type AccessTable = std::collections::HashMap<(String, &'static str), super::access::Access>;
    static ACCESS: OnceLock<AccessTable> = OnceLock::new();
    if d.probe {
        return Some(super::access::Access::Public);
    }
    ACCESS
        .get_or_init(|| {
            super::route_table()
                .into_iter()
                .map(|s| ((s.method.to_string(), s.path), s.access))
                .collect()
        })
        .get(&(d.method.to_string(), d.path))
        .copied()
}

/// Whether the route needs no credential (login, the probes).
pub fn is_public(d: &RouteDoc) -> bool {
    access_of(d) == Some(super::access::Access::Public)
}

//! Traffic validation (convention 12, second test): a layer around the admin router, compiled only under `cfg(any(test, feature =
//! "test-hooks"))`, that sends every exchange of the in-process router through the validator of the route's declaration.
//!
//! For each exchange on a DECLARED route (`MatchedPath` -> [`super::find`]):
//! - the response body is validated against the schema declared for its status (a status that is not declared is a violation; a `>= 400`
//!   body must be the `Error` envelope whose `code` is registered, has this status and is generic or listed by the route);
//! - when the response is `2xx`, the request body is validated against the declared request schema and the query parameter NAMES
//!   against the declared ones (a request the server accepted must satisfy its declaration);
//! - `text/event-stream` bodies are validated frame by frame as they are sent: the event name must be declared, the payload must match,
//!   data frames must carry an `id`.
//!
//! A violation CANNOT be ignored, twice over: the response is replaced by a `500` with the body `{"code": "openapi_violation", ...}`
//! naming the route, the status and the JSON pointer (so a test that checks any status or body fails), and the message is pushed to a
//! process-wide list that an `atexit` hook turns into exit status 101 for the whole test binary (so a test that swallowed the 500, or a
//! stream that cannot be replaced mid-flight, still fails the run). A route without a declaration cannot exist (`tests/openapi.rs` pins that every route of the table is declared); the layer skips what it cannot match.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde_json::{json, Value};

use super::{components, find, Resp, RouteDoc};

const MAX_BUFFERED: usize = 8 * 1024 * 1024;

static VIOLATIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static EXIT_HOOK: std::sync::Once = std::sync::Once::new();

/// The violations recorded so far in this process.
pub fn violations() -> Vec<String> {
    VIOLATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Fails (panics) when a violation was recorded; tests may call it at their end.
pub fn assert_clean() {
    let v = violations();
    assert!(v.is_empty(), "OpenAPI violations:\n{}", v.join("\n"));
}

extern "C" fn fail_on_violations() {
    let v = violations();
    if !v.is_empty() {
        eprintln!(
            "\nOpenAPI traffic validation failed ({} violation(s)):\n{}",
            v.len(),
            v.join("\n")
        );
        // SAFETY: `_exit` ends the process at once without running further handlers; it is the way an `atexit` hook sets the status.
        unsafe { libc::_exit(101) }
    }
}

fn record(message: String) {
    EXIT_HOOK.call_once(|| {
        // SAFETY: registers a plain `extern "C" fn()` that reads a process-wide mutex; test builds only.
        unsafe {
            libc::atexit(fail_on_violations);
        }
    });
    eprintln!("OpenAPI violation: {message}");
    VIOLATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(message);
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Validators

type Compiled = Arc<jsonschema::Validator>;

fn compile(schema: &Value) -> Result<Compiled, String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Compiled>>> = OnceLock::new();
    let key = schema.to_string();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
    {
        return Ok(v.clone());
    }
    let mut root = schema.clone();
    root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    root["components"] = json!({ "schemas": components::schemas() });
    let validator = jsonschema::options()
        .build(&root)
        .map_err(|e| format!("the declared schema does not compile: {e}"))?;
    let validator = Arc::new(validator);
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, validator.clone());
    Ok(validator)
}

/// `Err` names the first mismatches as `pointer: message`.
fn validate(schema: &Value, instance: &Value) -> Result<(), String> {
    let validator = compile(schema)?;
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .take(3)
        .map(|e| {
            format!(
                "{}: {}",
                if e.instance_path.to_string().is_empty() {
                    "(root)".to_string()
                } else {
                    e.instance_path.to_string()
                },
                e
            )
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Checks of one exchange

struct Exchange<'a> {
    doc: &'a RouteDoc,
    status: StatusCode,
    query: &'a [String],
    request: &'a Bytes,
}

fn context(doc: &RouteDoc, status: StatusCode) -> String {
    format!("{} {} -> {}", doc.method, doc.path, status.as_u16())
}

fn check_error(doc: &RouteDoc, status: StatusCode, body: &Bytes) -> Result<(), String> {
    if body.is_empty()
        && doc.method == "POST"
        && doc.path == "/v1/session"
        && status == StatusCode::UNAUTHORIZED
    {
        return Ok(()); // the one bodiless error: a failed login must not distinguish its causes (convention 4)
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| format!("an error body that is not JSON ({e})"))?;
    validate(&json!({ "$ref": "#/components/schemas/Error" }), &value)?;
    let code = value["code"].as_str().unwrap_or_default();
    match super::super::codes::status_of(code) {
        None => return Err(format!("code `{code}` is not registered")),
        Some(s) if s != status.as_u16() => {
            return Err(format!("code `{code}` is registered with status {s}"))
        }
        Some(_) => {}
    }
    let public = super::is_public(doc);
    if !super::codes_for(doc, public).contains(&code) {
        return Err(format!(
            "code `{code}` is neither generic nor declared by the route (`.errors(&[..])`)"
        ));
    }
    Ok(())
}

fn check_success_body(doc: &RouteDoc, status: StatusCode, body: &Bytes) -> Result<(), String> {
    let Some((_, resp)) = doc.responses.iter().find(|(s, _)| *s == status.as_u16()) else {
        return Err("the status is not declared".to_string());
    };
    match resp {
        Resp::NoContent if body.is_empty() => Ok(()),
        Resp::NoContent => Err("a body where none is declared".to_string()),
        Resp::Text(t) if body.as_ref() == t.as_bytes() => Ok(()),
        Resp::Text(t) => Err(format!("the body is not the text `{t}`")),
        Resp::Events | Resp::Ndjson(_) => {
            Err("a buffered body where a stream is declared".to_string())
        }
        Resp::Json(schema) => {
            let value: Value = serde_json::from_slice(body)
                .map_err(|e| format!("a body that is not JSON ({e})"))?;
            validate(schema, &value)
        }
    }
}

fn check_request(ex: &Exchange) -> Result<(), String> {
    let declared: Vec<&str> = ex.doc.query.iter().map(|p| p.name).collect();
    if let Some(extra) = ex.query.iter().find(|n| !declared.contains(&n.as_str())) {
        return Err(format!("the accepted request has the query parameter `{extra}`, which the route does not declare"));
    }
    match (&ex.doc.body, ex.request.is_empty()) {
        (Some(schema), false) => {
            let value: Value = serde_json::from_slice(ex.request)
                .map_err(|e| format!("the accepted request body is not JSON ({e})"))?;
            validate(schema, &value).map_err(|e| format!("request body {e}"))
        }
        (None, false) => {
            Err("the accepted request has a body the route does not declare".to_string())
        }
        _ => Ok(()),
    }
}

fn check_exchange(ex: &Exchange, response_body: &Bytes) -> Result<(), String> {
    if ex.status.as_u16() >= 400 {
        return check_error(ex.doc, ex.status, response_body);
    }
    check_success_body(ex.doc, ex.status, response_body)?;
    if ex.status.is_success() {
        check_request(ex)?;
    }
    Ok(())
}

fn violation_response(doc: &RouteDoc, status: StatusCode, message: &str) -> Response {
    let text = format!("{}: {message}", context(doc, status));
    record(text.clone());
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(json!({ "code": "openapi_violation", "message": text })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Streams

/// One SSE frame (`event:`, `id:`, `data:` lines; comments are ignored). `None` for a comment-only frame.
fn parse_frame(frame: &str) -> Option<(String, Option<String>, String)> {
    let (mut event, mut id, mut data) = (None, None, Vec::new());
    for line in frame.lines() {
        if let Some(v) = line.strip_prefix("event:") {
            event = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("id:") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
        }
    }
    event.map(|e| (e, id, data.join("\n")))
}

fn check_frame(doc: &RouteDoc, frame: &str) -> Result<(), String> {
    let Some((name, id, data)) = parse_frame(frame) else {
        return Ok(());
    };
    let Some((_, schema)) = doc.events.iter().find(|(n, _)| *n == name) else {
        return Err(format!("the event `{name}` is not declared"));
    };
    let control = matches!(name.as_str(), "reset" | "session_expired");
    if !control && id.is_none() {
        return Err(format!(
            "the data event `{name}` has no `id:` (convention 10)"
        ));
    }
    let value: Value = serde_json::from_str(&data)
        .map_err(|e| format!("the payload of `{name}` is not JSON ({e})"))?;
    validate(schema, &value).map_err(|e| format!("event `{name}` {e}"))
}

fn validated_stream(doc: &'static RouteDoc, status: StatusCode, body: Body) -> Body {
    let mut pending = String::new();
    let stream = body.into_data_stream().map(move |chunk| {
        if let Ok(bytes) = &chunk {
            pending.push_str(&String::from_utf8_lossy(bytes));
            while let Some(end) = pending.find("\n\n") {
                let frame: String = pending.drain(..end + 2).collect();
                if let Err(e) = check_frame(doc, &frame) {
                    record(format!("{}: {e}", context(doc, status)));
                }
            }
        }
        chunk
    });
    Body::from_stream(stream)
}

/// NDJSON bodies are validated line by line as they are sent: every complete line is one JSON document that must match the declared
/// row schema (a violation is recorded; the stream cannot be replaced mid-flight).
fn validated_ndjson(doc: &'static RouteDoc, status: StatusCode, row: Value, body: Body) -> Body {
    let mut pending = String::new();
    let stream = body.into_data_stream().map(move |chunk| {
        if let Ok(bytes) = &chunk {
            pending.push_str(&String::from_utf8_lossy(bytes));
            while let Some(end) = pending.find('\n') {
                let line: String = pending.drain(..=end).collect();
                if let Err(e) = check_ndjson_line(&row, line.trim_end()) {
                    record(format!("{}: {e}", context(doc, status)));
                }
            }
        }
        chunk
    });
    Body::from_stream(stream)
}

fn check_ndjson_line(row: &Value, line: &str) -> Result<(), String> {
    if line.is_empty() {
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(line).map_err(|e| format!("a line that is not JSON ({e})"))?;
    validate(row, &value).map_err(|e| format!("line {e}"))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The layer

fn query_names(query: Option<&str>) -> Vec<String> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split('=').next().unwrap_or_default().to_string())
        .collect()
}

fn is_json_or_text(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|t| t.starts_with("application/json") || t.starts_with("text/plain"))
}

/// The traffic validation layer; see the module comment.
pub(crate) async fn layer(req: Request, next: Next) -> Response {
    let matched = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string());
    let doc = matched
        .as_deref()
        .filter(|_| req.method() != Method::HEAD)
        .and_then(|p| find(req.method().as_str(), p));
    let Some(doc) = doc else {
        return next.run(req).await;
    };
    let query = query_names(req.uri().query());
    // The request body is copied as the handler reads it (never read ahead: a stalled upload must still meet the router's own timeout).
    let (parts, body) = req.into_parts();
    let seen: Arc<Mutex<Vec<u8>>> = Arc::default();
    let tee = {
        let seen = seen.clone();
        body.into_data_stream().map(move |chunk| {
            if let Ok(b) = &chunk {
                let mut s = seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if s.len() < MAX_BUFFERED {
                    s.extend_from_slice(b);
                }
            }
            chunk
        })
    };
    let resp = next
        .run(Request::from_parts(parts, Body::from_stream(tee)))
        .await;
    let request = Bytes::from(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    );
    let status = resp.status();
    if resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/event-stream"))
    {
        let (parts, body) = resp.into_parts();
        return Response::from_parts(parts, validated_stream(doc, status, body));
    }
    let ndjson_row = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|t| t.starts_with("application/x-ndjson"))
        .and_then(|_| {
            doc.responses.iter().find_map(|(s, r)| match r {
                Resp::Ndjson(row) if *s == status.as_u16() => Some(row.clone()),
                _ => None,
            })
        });
    if let Some(row) = ndjson_row {
        let (parts, body) = resp.into_parts();
        return Response::from_parts(parts, validated_ndjson(doc, status, row, body));
    }
    if !is_json_or_text(resp.headers()) {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BUFFERED).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let ex = Exchange {
        doc,
        status,
        query: &query,
        request: &request,
    };
    match check_exchange(&ex, &bytes) {
        Ok(()) => Response::from_parts(parts, Body::from(bytes)),
        Err(message) => violation_response(doc, status, &message),
    }
}

/// Compiles every declared schema (request, responses, stream frames) and every component; the failures, named by route.
pub fn compile_errors() -> Vec<String> {
    let mut out = Vec::new();
    for (name, schema) in components::schemas() {
        if let Err(e) = compile(&json!({ "$ref": format!("#/components/schemas/{name}") }))
            .map(|_| ())
            .and(compile(&schema).map(|_| ()))
        {
            out.push(format!("component {name}: {e}"));
        }
    }
    for d in super::declared() {
        let mut schemas: Vec<&Value> = d
            .body
            .iter()
            .chain(d.events.iter().map(|(_, s)| s))
            .chain(d.query.iter().map(|p| &p.schema))
            .collect();
        schemas.extend(d.responses.iter().filter_map(|(_, r)| match r {
            Resp::Json(s) | Resp::Ndjson(s) => Some(s),
            _ => None,
        }));
        for s in schemas {
            if let Err(e) = compile(s) {
                out.push(format!("{} {}: {e}", d.method, d.path));
            }
        }
    }
    out
}

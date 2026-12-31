//! Assembles the OpenAPI 3.1 document from the route table, the declarations and the component schemas.

use serde_json::{json, Map, Value};

use super::{codes_for, components, declared, openapi_path, Param, Resp, RouteDoc};
use crate::admin::access::Access;
use crate::admin::codes;

const DESCRIPTION: &str = "The HTTP API of the KubeClaw coordinator's admin listener. Compatibility (docs/API-COMPATIBILITY.md): from the 0.1.0 tag, \
`/v1` is stable (paths, methods, documented parameters, response keys and their types, error codes and their statuses, stream event names and payload keys); \
within `/v1` fields and enum values may be added but never removed or retyped, so a client must ignore unknown fields and treat unknown enum values generically; \
a removal needs one minor release of deprecation (`deprecated: true`, and the CHANGELOG under \"API\"). `/admin` may change between minor versions. \
`x-kubeclaw-stability` says which applies to an operation (`stable` or `may-change`). \
The response schemas are CLOSED IN THIS VERSION of the document (`additionalProperties: false` describes exactly what this server version emits); \
clients and generated code must still ignore unknown keys, as the compatibility rules say, and must not be configured to reject additions. \
See docs/ADMIN-API.md for the prose reference.";

fn access_label(a: &Access) -> String {
    match a {
        Access::Public => "public".to_string(),
        Access::Authenticated { .. } => "authenticated".to_string(),
        Access::Grant { resource, verb } => {
            format!("{} {}", crate::admin::escalation::verb_str(*verb), resource)
        }
    }
}

fn param_json(p: &Param, location: &str) -> Value {
    let mut v = json!({ "name": p.name, "in": location, "required": p.required, "description": p.doc, "schema": p.schema });
    if let Some(note) = p.deprecated {
        v["deprecated"] = json!(true);
        v["description"] = json!(format!("{} Deprecated {note}", p.doc));
    }
    v
}

fn path_params(template: &str) -> Vec<Value> {
    template
        .split('/')
        .filter_map(|s| s.strip_prefix(':'))
        .map(|n| json!({ "name": n, "in": "path", "required": true, "schema": { "type": "string" } }))
        .collect()
}

fn error_responses(d: &RouteDoc) -> Map<String, Value> {
    let mut by_status: std::collections::BTreeMap<u16, Vec<String>> = Default::default();
    for code in codes_for(d, super::is_public(d)) {
        if let Some(spec) = codes::CODES.iter().find(|c| c.code == code) {
            by_status
                .entry(spec.status)
                .or_default()
                .push(format!("`{}`", spec.code));
        }
    }
    by_status
        .into_iter()
        .map(|(status, lines)| {
            (
                status.to_string(),
                json!({
                    "description": format!("The error envelope; codes: {} (meanings: the error table of docs/ADMIN-API.md).", lines.join(", ")),
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } }
                }),
            )
        })
        .collect()
}

fn success_responses(d: &RouteDoc) -> Map<String, Value> {
    let mut out = Map::new();
    for (status, resp) in &d.responses {
        let v = match resp {
            Resp::Json(s) => {
                json!({ "description": "Success.", "content": { "application/json": { "schema": s } } })
            }
            Resp::NoContent => json!({ "description": "Success, no body." }),
            Resp::Text(t) => {
                json!({ "description": format!("Plain text `{t}`."), "content": { "text/plain": { "schema": { "const": t } } } })
            }
            Resp::Ndjson(row) => json!({
                "description": "A stream of newline-delimited JSON, oldest first; every line matches `x-kubeclaw-line-schema`.",
                "content": { "application/x-ndjson": { "schema": { "type": "string" }, "x-kubeclaw-line-schema": row } }
            }),
            Resp::Binary => json!({
                "description": "The raw bytes of the file; `Content-Length` is its size and `X-Kubeclaw-Export-Sha256` its digest. The connection is aborted (fewer bytes than `Content-Length`) when the bytes do not match.",
                "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } }
            }),
            Resp::Events => json!({
                "description": "A server-sent-events stream (convention 10); the frames are listed under `x-kubeclaw-events`.",
                "content": { "text/event-stream": { "schema": { "type": "string" } } }
            }),
        };
        out.insert(status.to_string(), v);
    }
    out
}

pub(super) fn operation(d: &RouteDoc) -> Value {
    let access = super::access_of(d);
    let mut parameters = path_params(d.path);
    parameters.extend(d.query.iter().map(|p| param_json(p, "query")));
    parameters.extend(d.headers.iter().map(|p| param_json(p, "header")));
    let mut responses = success_responses(d);
    responses.extend(error_responses(d));
    let mut op = json!({
        "operationId": format!("{}_{}", d.method.to_lowercase(), openapi_path(d.path).trim_matches('/').replace(['/', '{', '}', '-'], "_")),
        "summary": d.summary,
        "tags": [d.tag],
        "parameters": parameters,
        "responses": responses,
        "x-kubeclaw-access": access.as_ref().map_or_else(|| "public".to_string(), access_label),
        "x-kubeclaw-stability": d.stability(),
    });
    if let Some(note) = d.deprecated {
        op["deprecated"] = json!(true);
        op["description"] = json!(format!("Deprecated {note}"));
    }
    if let Some(Access::Authenticated {
        handler_enforced: Some(rule),
    }) = access
    {
        op["x-kubeclaw-handler-rule"] = json!(rule);
    }
    if !matches!(access, Some(Access::Public)) {
        op["security"] = json!([{ "bearer": [] }]);
    }
    if let Some(body) = &d.body {
        op["requestBody"] =
            json!({ "required": true, "content": { "application/json": { "schema": body } } });
    }
    if !d.events.is_empty() {
        let events: Map<String, Value> = d
            .events
            .iter()
            .map(|(n, s)| (n.to_string(), s.clone()))
            .collect();
        op["x-kubeclaw-events"] = Value::Object(events);
    }
    op
}

pub(super) fn build() -> Value {
    let mut paths: Map<String, Value> = Map::new();
    let mut put = |path: &str, method: &str, op: Value| {
        let item = paths.entry(openapi_path(path)).or_insert_with(|| json!({}));
        item.as_object_mut()
            .expect("a path item is an object")
            .insert(method.to_lowercase(), op);
    };
    let docs = declared();
    // Every route of the table is declared (`tests/openapi.rs` pins it), so the declarations are the whole document.
    for d in docs {
        put(d.path, d.method, operation(d));
    }
    let mut tags: Vec<&str> = docs.iter().map(|d| d.tag).collect();
    tags.sort_unstable();
    tags.dedup();
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "KubeClaw admin API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": DESCRIPTION,
        },
        "tags": tags.iter().map(|t| json!({ "name": t })).collect::<Vec<_>>(),
        "paths": Value::Object(paths),
        "components": {
            "schemas": Value::Object(components::schemas().clone()),
            "securitySchemes": components::security_schemes(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::super::{doc, schema};
    use super::*;

    #[test]
    fn a_deprecated_route_parameter_and_key_say_so() {
        let plain = operation(&doc("GET", "/v1/session", "x", "session").query(
            "a",
            schema::string(),
            "A.",
        ));
        assert!(plain.get("deprecated").is_none());
        assert!(plain["parameters"][0].get("deprecated").is_none());

        let d = doc("GET", "/v1/session", "x", "session")
            .query("a", schema::string(), "A.")
            .query("b", schema::string(), "B.")
            .deprecate_param("b", "since 0.2: use `a`")
            .deprecated("since 0.3: use `GET /v1/other`");
        let op = operation(&d);
        assert_eq!(op["deprecated"], true);
        assert_eq!(
            op["description"],
            "Deprecated since 0.3: use `GET /v1/other`"
        );
        let params = op["parameters"].as_array().unwrap();
        let by = |n: &str| params.iter().find(|p| p["name"] == n).unwrap();
        assert!(by("a").get("deprecated").is_none());
        assert_eq!(by("b")["deprecated"], true);
        assert!(by("b")["description"]
            .as_str()
            .unwrap()
            .contains("since 0.2: use `a`"));

        let key = schema::deprecated(schema::string(), "since 0.2: use `name`");
        assert_eq!(key["deprecated"], true);
        assert_eq!(key["type"], "string");
    }

    #[test]
    #[should_panic(expected = "declares no parameter")]
    fn deprecating_an_undeclared_parameter_is_a_declaration_bug() {
        let _ = doc("GET", "/v1/session", "x", "session").deprecate_param("zz", "since 0.2");
    }
}

//! The errors of the routes whose body is a schema-validated document (registry manifests, sandboxes, channel instances): an unknown
//! property is `400 unknown_field` like on every other route, any other schema or semantic failure `400 invalid_manifest`, both with
//! `field` as a dotted path. The open values inside a manifest (`args_json_schema`, `env`, hook configuration) are whatever the
//! schema allows there: strictness applies to the manifest's own properties.

use kubeclaw_proto::SchemaError;

use super::error::AdminError;

/// `/limits/x` -> `limits.x`; the root is `None`.
fn dotted(pointer: &str) -> Option<String> {
    let p = pointer.trim_matches('/').replace('/', ".");
    (!p.is_empty()).then_some(p)
}

/// The first property name of jsonschema's "Additional properties are not allowed ('a' was unexpected)".
fn unexpected(message: &str) -> Option<&str> {
    message
        .strip_prefix("Additional properties are not allowed (")?
        .split('\'')
        .nth(1)
}

/// The 400 for a document that failed its schema: `unknown_field` for an unknown property, else `code` (the route's own
/// `invalid_<document>` code).
pub(crate) fn schema_error_as(code: &'static str, e: &SchemaError) -> AdminError {
    let at = dotted(&e.pointer);
    if let Some(name) = unexpected(&e.message) {
        let field = at.map_or_else(|| name.to_string(), |p| format!("{p}.{name}"));
        return AdminError::bad_request(
            "unknown_field",
            format!("`{field}` is not a field of this request"),
        )
        .with_field(field);
    }
    let err = AdminError::bad_request(code, e.to_string());
    match at {
        Some(f) => err.with_field(f),
        None => err,
    }
}

/// [`schema_error_as`] for a registry manifest.
pub(crate) fn schema_error(e: &SchemaError) -> AdminError {
    schema_error_as("invalid_manifest", e)
}

/// The 400 for a manifest that parses but breaks a rule the schema cannot state.
pub(crate) fn invalid_manifest(message: impl Into<String>) -> AdminError {
    AdminError::bad_request("invalid_manifest", message)
}

/// The 400 for a URL name that is not the body's own: `field` is the body field that differs.
pub(crate) fn name_mismatch(url_value: &str, field: &str, body_value: &str) -> AdminError {
    AdminError::bad_request(
        "name_mismatch",
        format!("the URL value {url_value:?} does not match the body's `{field}` {body_value:?}"),
    )
    .with_field(field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_additional_property_is_an_unknown_field_with_its_path() {
        let e = schema_error(&SchemaError {
            pointer: "/limits".into(),
            message: "Additional properties are not allowed ('zzz' was unexpected)".into(),
        });
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("unknown_field", Some("limits.zzz"))
        );
        let e = schema_error(&SchemaError {
            pointer: "".into(),
            message: "Additional properties are not allowed ('a', 'b' were unexpected)".into(),
        });
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("unknown_field", Some("a"))
        );
    }

    #[test]
    fn any_other_failure_is_an_invalid_manifest_with_the_path() {
        let e = schema_error(&SchemaError {
            pointer: "/name".into(),
            message: "\"x\" is not valid".into(),
        });
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("invalid_manifest", Some("name"))
        );
        let e = schema_error(&SchemaError {
            pointer: "".into(),
            message: "\"name\" is a required property".into(),
        });
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("invalid_manifest", None)
        );
    }
}

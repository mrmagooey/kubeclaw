use once_cell::sync::Lazy;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaKind {
    ToolInvocation,
    ToolResult,
    Catalog,
    ManifestTool,
    ManifestCapability,
    ManifestChannel,
    ManifestChannelInstance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    pub pointer: String,
    pub message: String,
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.pointer, self.message)
    }
}
impl std::error::Error for SchemaError {}

macro_rules! compiled {
    ($name:literal) => {
        Lazy::new(|| {
            let raw: Value = serde_json::from_str(include_str!(concat!("../schemas/", $name)))
                .expect("schema is valid JSON");
            jsonschema::validator_for(&raw).expect("schema compiles")
        })
    };
}

static TOOL_INVOCATION: Lazy<jsonschema::Validator> = compiled!("tool-invocation.schema.json");
static TOOL_RESULT: Lazy<jsonschema::Validator> = compiled!("tool-result.schema.json");
static CATALOG: Lazy<jsonschema::Validator> = compiled!("catalog.schema.json");
static MANIFEST_TOOL: Lazy<jsonschema::Validator> = compiled!("manifest-tool.schema.json");
static MANIFEST_CAPABILITY: Lazy<jsonschema::Validator> =
    compiled!("manifest-capability.schema.json");
static MANIFEST_CHANNEL: Lazy<jsonschema::Validator> = compiled!("manifest-channel.schema.json");
static MANIFEST_CHANNEL_INSTANCE: Lazy<jsonschema::Validator> =
    compiled!("manifest-channel-instance.schema.json");

fn validator(kind: SchemaKind) -> &'static jsonschema::Validator {
    match kind {
        SchemaKind::ToolInvocation => &TOOL_INVOCATION,
        SchemaKind::ToolResult => &TOOL_RESULT,
        SchemaKind::Catalog => &CATALOG,
        SchemaKind::ManifestTool => &MANIFEST_TOOL,
        SchemaKind::ManifestCapability => &MANIFEST_CAPABILITY,
        SchemaKind::ManifestChannel => &MANIFEST_CHANNEL,
        SchemaKind::ManifestChannelInstance => &MANIFEST_CHANNEL_INSTANCE,
    }
}

/// Validate `value` against `kind`, returning the first error.
///
/// The error message includes the failing property name so callers (and tests)
/// can assert on *which* constraint failed, not merely that something did.
pub fn validate(kind: SchemaKind, value: &Value) -> Result<(), SchemaError> {
    match validator(kind).validate(value) {
        Ok(()) => Ok(()),
        Err(e) => Err(SchemaError {
            pointer: e.instance_path.to_string(),
            message: e.to_string(),
        }),
    }
}

/// Validates that `schema` is usable as a tool manifest's
/// `args_json_schema`: (1) it must itself be a syntactically valid JSON
/// Schema -- `manifest-tool.schema.json`'s own `"args_json_schema": {"type":
/// "object"}` only checks that the value is a JSON object, not that it is a
/// well-formed schema, so `{"type": "nope"}` nested anywhere inside passes
/// that check and would otherwise reach the LLM's tools array unexamined --
/// and (2) it must declare a top-level `"type": "object"`, which the
/// Anthropic Messages API requires of every tool's `input_schema`
/// (`crates/coordinator/src/llm/anthropic.rs`'s `build_request_body` sends
/// `args_json_schema` verbatim as `input_schema`; Anthropic's API rejects a
/// non-object `input_schema`). A malformed schema here would fail every
/// turn for every principal who can see the tool, not just the admin who
/// registered it -- hence catching it at registration instead.
///
/// `jsonschema::validator_for` doubles as the meta-schema check: compiling
/// a schema validates its own keywords against what each keyword's value is
/// allowed to be (e.g. `"type"` must be one of the known type names or an
/// array of them), which is exactly meta-schema validation for the
/// keywords actually present.
pub fn validate_args_json_schema(schema: &Value) -> Result<(), String> {
    if let Err(e) = jsonschema::validator_for(schema) {
        return Err(format!("args_json_schema is not a valid JSON Schema: {e}"));
    }
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(
            "args_json_schema must declare a top-level \"type\": \"object\" \
             (the Anthropic Messages API requires an object input_schema)"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_args_json_schema_accepts_a_well_formed_object_schema() {
        assert!(validate_args_json_schema(&serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        }))
        .is_ok());
    }

    /// Mutation that must make this fail: drop the top-level `"type" ==
    /// "object"` check.
    #[test]
    fn validate_args_json_schema_rejects_a_non_object_top_level_type() {
        let err = validate_args_json_schema(&serde_json::json!({ "type": "string" }))
            .expect_err("a string schema must be rejected");
        assert!(err.contains("object"), "got: {err}");
    }

    #[test]
    fn validate_args_json_schema_rejects_an_empty_schema_with_no_declared_type() {
        let err = validate_args_json_schema(&serde_json::json!({}))
            .expect_err("an empty schema declares no top-level type and must be rejected");
        assert!(err.contains("object"), "got: {err}");
    }

    /// Mutation that must make this fail: drop the `jsonschema::validator_for`
    /// call and only check the top-level `"type"`.
    #[test]
    fn validate_args_json_schema_rejects_a_schema_that_is_malformed_below_the_top_level() {
        let err = validate_args_json_schema(&serde_json::json!({
            "type": "object",
            "properties": { "x": { "type": "nope" } }
        }))
        .expect_err("a nested invalid \"type\" value must be rejected");
        assert!(err.contains("not a valid JSON Schema"), "got: {err}");
    }
}

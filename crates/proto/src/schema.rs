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

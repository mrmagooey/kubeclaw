use once_cell::sync::Lazy;
use serde_json::Value;

/// A `jsonschema::Retrieve` that refuses to resolve any external resource --
/// no HTTP(S) fetch, no local file read -- for every `.build()` call in this
/// module, admin-submitted schema or not.
///
/// `jsonschema` 0.26.2's own `DefaultRetriever` (used by every call that
/// doesn't install a custom retriever, including `jsonschema::validator_for`)
/// resolves `http(s)://` `$ref`/`$schema` targets via
/// `reqwest::blocking::get` -- with no timeout -- and `file://` targets via
/// `std::fs::File::open`, whenever the crate's `resolve-http`/`resolve-file`
/// features are enabled (they are on by default). `validate_args_json_schema`
/// below compiles an admin-submitted schema synchronously inside an async
/// axum handler (`crates/coordinator/src/admin/registry_routes.rs`'s
/// `validate_tool_manifest`); left on `DefaultRetriever`, any principal
/// holding `admin:tools` could point a `$ref` at an arbitrary URL (SSRF)
/// or a local path (arbitrary file read) and, since the blocking HTTP
/// fetch carries no timeout, hang the tokio worker thread it runs on
/// indefinitely.
///
/// This crate's `Cargo.toml` also sets
/// `jsonschema = { default-features = false }`, which drops
/// `resolve-http`/`resolve-file` (and the `reqwest` dependency they pull in)
/// from the build entirely -- that is the actual fix. This retriever is
/// belt-and-braces on top of it, not a substitute: every `.build()` call in
/// this file installs it explicitly, so a future accidental re-enabling of
/// those features elsewhere in the dependency graph would still leave every
/// schema compiled here refusing to fetch anything, because none of them
/// fall back to `DefaultRetriever`.
///
/// Internal references within the document being compiled (`#/$defs/...`,
/// `#/definitions/...`) are resolved directly from that document and never
/// reach this retriever at all; neither do this crate's embedded schemas'
/// own `"$schema": "https://json-schema.org/draft/2020-12/schema"` values --
/// `referencing` (jsonschema's dependency) recognises every standard draft
/// URI as a built-in, locally-known meta-schema and never fetches it. None
/// of the seven schemas embedded in `crates/proto/schemas/` contain a
/// `$ref` at all, so none of them need external resolution to compile.
struct NoExternalResolution;

impl jsonschema::Retrieve for NoExternalResolution {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<&str>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!(
            "external schema resolution is disabled; refused to fetch {}",
            uri.as_str()
        )
        .into())
    }
}

/// Compiles `raw` with `NoExternalResolution` installed -- see that type's
/// doc comment for why every schema this crate compiles goes through this
/// instead of `jsonschema::validator_for`/`jsonschema::validate`, both of
/// which use `DefaultRetriever`.
#[allow(clippy::result_large_err)]
fn build_validator(
    raw: &Value,
) -> Result<jsonschema::Validator, jsonschema::ValidationError<'static>> {
    jsonschema::options()
        .with_retriever(NoExternalResolution)
        .build(raw)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaKind {
    ToolInvocation,
    ToolResult,
    Catalog,
    ManifestTool,
    ManifestSandbox,
    ManifestCapability,
    ManifestChannel,
    ManifestChannelInstance,
    HookOnAttachmentArgs,
    HookLifecycleArgs,
    HookOnTurnPreArgs,
    HookOnTurnPostArgs,
    HookOnToolResultArgs,
    HookOnTurnReplyArgs,
    HookOnToolCallArgs,
    HookOnTaskCompleteArgs,
    HookResult,
    EgressProfiles,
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
            build_validator(&raw).expect("schema compiles")
        })
    };
}

static TOOL_INVOCATION: Lazy<jsonschema::Validator> = compiled!("tool-invocation.schema.json");
static TOOL_RESULT: Lazy<jsonschema::Validator> = compiled!("tool-result.schema.json");
static CATALOG: Lazy<jsonschema::Validator> = compiled!("catalog.schema.json");
static MANIFEST_TOOL: Lazy<jsonschema::Validator> = compiled!("manifest-tool.schema.json");
static MANIFEST_SANDBOX: Lazy<jsonschema::Validator> = compiled!("manifest-sandbox.schema.json");
static MANIFEST_CAPABILITY: Lazy<jsonschema::Validator> =
    compiled!("manifest-capability.schema.json");
static MANIFEST_CHANNEL: Lazy<jsonschema::Validator> = compiled!("manifest-channel.schema.json");
static MANIFEST_CHANNEL_INSTANCE: Lazy<jsonschema::Validator> =
    compiled!("manifest-channel-instance.schema.json");
static HOOK_ON_ATTACHMENT_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-attachment-args.schema.json");
static HOOK_LIFECYCLE_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-lifecycle-args.schema.json");
static HOOK_ON_TURN_PRE_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-turn-pre-args.schema.json");
static HOOK_ON_TURN_POST_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-turn-post-args.schema.json");
static HOOK_ON_TOOL_RESULT_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-tool-result-args.schema.json");
static HOOK_ON_TURN_REPLY_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-turn-reply-args.schema.json");
static HOOK_ON_TOOL_CALL_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-tool-call-args.schema.json");
static HOOK_ON_TASK_COMPLETE_ARGS: Lazy<jsonschema::Validator> =
    compiled!("hook-on-task-complete-args.schema.json");
static HOOK_RESULT: Lazy<jsonschema::Validator> = compiled!("hook-result.schema.json");
static EGRESS_PROFILES: Lazy<jsonschema::Validator> = compiled!("egress-profiles.schema.json");

/// The published JSON Schema document of a manifest kind (the file under `schemas/`), for the machine-readable API reference.
/// `None` for the kinds that are not manifests.
pub fn manifest_document(kind: SchemaKind) -> Option<Value> {
    let text = match kind {
        SchemaKind::ManifestTool => include_str!("../schemas/manifest-tool.schema.json"),
        SchemaKind::ManifestSandbox => include_str!("../schemas/manifest-sandbox.schema.json"),
        SchemaKind::ManifestCapability => include_str!("../schemas/manifest-capability.schema.json"),
        SchemaKind::ManifestChannel => include_str!("../schemas/manifest-channel.schema.json"),
        SchemaKind::ManifestChannelInstance => {
            include_str!("../schemas/manifest-channel-instance.schema.json")
        }
        _ => return None,
    };
    serde_json::from_str(text).ok()
}

fn validator(kind: SchemaKind) -> &'static jsonschema::Validator {
    match kind {
        SchemaKind::ToolInvocation => &TOOL_INVOCATION,
        SchemaKind::ToolResult => &TOOL_RESULT,
        SchemaKind::Catalog => &CATALOG,
        SchemaKind::ManifestTool => &MANIFEST_TOOL,
        SchemaKind::ManifestSandbox => &MANIFEST_SANDBOX,
        SchemaKind::ManifestCapability => &MANIFEST_CAPABILITY,
        SchemaKind::ManifestChannel => &MANIFEST_CHANNEL,
        SchemaKind::ManifestChannelInstance => &MANIFEST_CHANNEL_INSTANCE,
        SchemaKind::HookOnAttachmentArgs => &HOOK_ON_ATTACHMENT_ARGS,
        SchemaKind::HookLifecycleArgs => &HOOK_LIFECYCLE_ARGS,
        SchemaKind::HookOnTurnPreArgs => &HOOK_ON_TURN_PRE_ARGS,
        SchemaKind::HookOnTurnPostArgs => &HOOK_ON_TURN_POST_ARGS,
        SchemaKind::HookOnToolResultArgs => &HOOK_ON_TOOL_RESULT_ARGS,
        SchemaKind::HookOnTurnReplyArgs => &HOOK_ON_TURN_REPLY_ARGS,
        SchemaKind::HookOnToolCallArgs => &HOOK_ON_TOOL_CALL_ARGS,
        SchemaKind::HookOnTaskCompleteArgs => &HOOK_ON_TASK_COMPLETE_ARGS,
        SchemaKind::HookResult => &HOOK_RESULT,
        SchemaKind::EgressProfiles => &EGRESS_PROFILES,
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
            message: safe_message(&e),
        }),
    }
}

/// The text of a validation failure without the instance: jsonschema's own `Display` quotes the offending value of the document, which a
/// message of the admin API must never carry. Only the schema's own words remain (limits, property names the schema defines, types).
fn safe_message(e: &jsonschema::ValidationError<'_>) -> String {
    use jsonschema::error::ValidationErrorKind as K;
    match &e.kind {
        // The names are the document's own keys: the caller bounds and places them (admin `manifest_error`).
        K::AdditionalProperties { .. } => e.to_string(),
        K::Required { property } => format!("{property} is a required property"),
        K::MaxItems { limit } => format!("has more than {limit} items"),
        K::MinItems { limit } => format!("has fewer than {limit} items"),
        K::MaxLength { limit } => format!("is longer than {limit} characters"),
        K::MinLength { limit } => format!("is shorter than {limit} characters"),
        K::MaxProperties { limit } => format!("has more than {limit} properties"),
        K::MinProperties { limit } => format!("has fewer than {limit} properties"),
        K::Maximum { limit } => format!("is greater than the maximum of {limit}"),
        K::Minimum { limit } => format!("is less than the minimum of {limit}"),
        K::ExclusiveMaximum { limit } => format!("is not less than {limit}"),
        K::ExclusiveMinimum { limit } => format!("is not greater than {limit}"),
        K::MultipleOf { multiple_of } => format!("is not a multiple of {multiple_of}"),
        K::Enum { options } => format!("is not one of {options}"),
        K::Constant { expected_value } => format!("is not the constant {expected_value}"),
        K::Type { kind } => format!("is not of type {kind:?}"),
        K::Pattern { pattern } => format!("does not match the pattern {pattern:?}"),
        K::Format { format } => format!("is not a valid {format:?}"),
        K::UniqueItems => "has duplicate items".to_string(),
        K::AnyOf | K::OneOfNotValid => "is not valid under any of the allowed shapes".to_string(),
        _ => "does not satisfy the schema".to_string(),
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
/// Compiling doubles as the meta-schema check: it validates the schema's own
/// keywords against what each keyword's value is allowed to be (e.g.
/// `"type"` must be one of the known type names or an array of them), which
/// is exactly meta-schema validation for the keywords actually present.
///
/// Compilation happens with external resolution disabled (`build_validator`,
/// via `NoExternalResolution` -- see its doc comment): `schema` is
/// admin-submitted, arbitrary JSON, so a `$ref`/`$schema` naming an
/// `http(s)://` or `file://` target must never be fetched or read -- doing
/// so from inside this synchronous call, made from an async axum handler,
/// would let any `admin:tools` principal trigger SSRF, local file
/// disclosure, or hang the worker thread on an unbounded blocking request.
/// A schema with any external `$ref`, or a `$schema` naming a draft this
/// crate can't already resolve locally, is rejected as a 400 rather than
/// fetched; an internal `#/$defs/...`/`#/definitions/...` ref still
/// resolves, since those never reach the retriever at all.
pub fn validate_args_json_schema(schema: &Value) -> Result<(), String> {
    // The compiler's own text quotes the offending value of the caller's document; it is not forwarded.
    if build_validator(schema).is_err() {
        return Err("args_json_schema is not a valid JSON Schema".to_string());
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

/// Why `ArgsSchema::compile_checked` refused a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// Outside the bounded subset: accepted by the platform but never evaluated.
    Outside(crate::schema_subset::SubsetRefusal),
    /// Inside the subset, but the `jsonschema` library still refuses to build it.
    Invalid(String),
}

impl CompileError {
    /// Closed metric label; one of `schema_subset::ALL_REASONS`.
    pub fn reason(&self) -> &'static str {
        match self {
            CompileError::Outside(r) => r.reason(),
            CompileError::Invalid(_) => "invalid",
        }
    }
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::Outside(r) => {
                write!(f, "outside the validated subset ({})", r.reason())
            }
            CompileError::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for CompileError {}

/// A compiled tool-argument schema (a registry tool's `args_json_schema` or a capability's MCP `inputSchema`), for
/// checking model-produced `arguments` before dispatch. Compiled through `build_validator`, so a `$ref` to an
/// external resource is refused at compile time, never fetched.
pub struct ArgsSchema(jsonschema::Validator, usize, usize);

impl ArgsSchema {
    /// `Err` when `schema` is outside the validated subset or is not a compilable JSON Schema (the caller decides
    /// what that means; the dispatch path fails open). The text starts `outside the validated subset (<reason>)` for
    /// the first kind.
    pub fn compile(schema: &Value) -> Result<Self, String> {
        Self::compile_checked(schema).map_err(|e| e.to_string())
    }

    /// Like `compile`, but says why: the schema is first reduced to the bounded subset (`inline_bounded`), and the
    /// validator is built from the inlined copy, never from `schema`, so no recursive or unbounded schema ever
    /// reaches the `jsonschema` library.
    pub fn compile_checked(schema: &Value) -> Result<Self, CompileError> {
        let inlined = crate::schema_subset::inline_bounded_counted(schema).map_err(CompileError::Outside)?;
        let dropped = inlined.dropped.map_or(0, |(n, _)| n);
        // `format` stays annotation-only whatever `$schema` declares (draft-04/06/07 would otherwise assert it): a
        // loosely formed uri/email from the model must not be refused where a 2020-12 schema would accept it.
        jsonschema::options()
            .with_retriever(NoExternalResolution)
            .should_validate_formats(false)
            .build(&inlined.value)
            .map(|v| Self(v, inlined.patterns, dropped))
            .map_err(|e| CompileError::Invalid(e.to_string()))
    }

    /// How many `pattern` keywords the subset could not take and left out of the validated copy (the rest of the schema is
    /// still validated).
    pub fn dropped_patterns(&self) -> usize {
        self.2
    }

    /// Whether the schema holds any `pattern` or `patternProperties` (regular-expression work per validation).
    pub fn has_patterns(&self) -> bool {
        self.1 > 0
    }

    /// Whether `args` satisfies the schema; builds no violation text.
    pub fn is_valid(&self, args: &Value) -> bool {
        self.0.is_valid(args)
    }

    /// Every violation as `"<instance pointer>: <message>"`, in the validator's order; empty means valid.
    pub fn errors(&self, args: &Value) -> Vec<String> {
        self.0
            .iter_errors(args)
            .map(|e| {
                let at = e.instance_path.to_string();
                format!("{}: {}", if at.is_empty() { "(root)" } else { &at }, e)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_tool_manifest() -> Value {
        serde_json::json!({
            "name": "echo", "image": format!("r/echo@sha256:{}", "a".repeat(64)), "description": "d",
            "args_json_schema": {"type": "object"}, "credentials": [], "timeout_seconds": 5,
            "needs_workspace": false
        })
    }

    fn minimal_capability_manifest() -> Value {
        serde_json::json!({
            "name": "cap", "image": format!("r/cap@sha256:{}", "a".repeat(64)),
            "endpoint": "http://cap.svc:8080", "credentials": [], "hooks": []
        })
    }

    #[test]
    fn tool_manifest_requires_approval_accepts_bool_refuses_string() {
        for ok in [serde_json::json!(true), serde_json::json!(false)] {
            let mut m = minimal_tool_manifest();
            m["requires_approval"] = ok;
            assert!(validate(SchemaKind::ManifestTool, &m).is_ok());
        }
        let mut m = minimal_tool_manifest();
        m["requires_approval"] = serde_json::json!("yes");
        assert!(validate(SchemaKind::ManifestTool, &m).is_err());
    }

    #[test]
    fn tool_manifest_parallel_safe_accepts_bool_refuses_string_and_null() {
        assert!(validate(SchemaKind::ManifestTool, &minimal_tool_manifest()).is_ok(), "absent is fine");
        for ok in [serde_json::json!(true), serde_json::json!(false)] {
            let mut m = minimal_tool_manifest();
            m["parallel_safe"] = ok.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_ok(), "{ok}");
        }
        for bad in [serde_json::json!("yes"), serde_json::json!(null), serde_json::json!(1), serde_json::json!([true])] {
            let mut m = minimal_tool_manifest();
            m["parallel_safe"] = bad.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn tool_manifest_scratch_mib_accepts_1_and_65536_refuses_0_65537_float_and_string() {
        assert!(
            validate(SchemaKind::ManifestTool, &minimal_tool_manifest()).is_ok(),
            "absent is fine"
        );
        for ok in [serde_json::json!(1), serde_json::json!(256), serde_json::json!(65536)] {
            let mut m = minimal_tool_manifest();
            m["scratch_mib"] = ok.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::json!(0),
            serde_json::json!(65537),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("8"),
            serde_json::json!(null),
        ] {
            let mut m = minimal_tool_manifest();
            m["scratch_mib"] = bad.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_err(), "{bad}");
        }
    }

    #[test]
    fn tool_manifest_run_as_accepts_ids_in_range_and_refuses_root_missing_halves_extras_and_non_integers() {
        assert!(validate(SchemaKind::ManifestTool, &minimal_tool_manifest()).is_ok(), "absent is fine");
        for ok in [
            serde_json::json!({"uid": 1, "gid": 1}),
            serde_json::json!({"uid": 1000, "gid": 2000}),
            serde_json::json!({"uid": 2147483647, "gid": 2147483647}),
        ] {
            let mut m = minimal_tool_manifest();
            m["run_as"] = ok.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::json!({"uid": 0, "gid": 1000}),
            serde_json::json!({"uid": 1000, "gid": 0}),
            serde_json::json!({"uid": 2147483648u64, "gid": 1}),
            serde_json::json!({"uid": 1, "gid": 2147483648u64}),
            serde_json::json!({"uid": -1, "gid": 1}),
            serde_json::json!({"uid": 1000}),
            serde_json::json!({"gid": 1000}),
            serde_json::json!({}),
            serde_json::json!({"uid": 1000, "gid": 1000, "groups": [1]}),
            serde_json::json!({"uid": 1000.5, "gid": 1000}),
            serde_json::json!({"uid": "1000", "gid": 1000}),
            serde_json::json!(1000),
            serde_json::json!("1000:1000"),
            serde_json::json!(null),
        ] {
            let mut m = minimal_tool_manifest();
            m["run_as"] = bad.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_err(), "{bad}");
        }
    }

    #[test]
    fn tool_manifest_shm_mib_accepts_1_and_65536_refuses_0_65537_float_and_string() {
        for ok in [serde_json::json!(1), serde_json::json!(128), serde_json::json!(65536)] {
            let mut m = minimal_tool_manifest();
            m["shm_mib"] = ok.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_ok(), "{ok}");
        }
        for bad in [
            serde_json::json!(0),
            serde_json::json!(65537),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("128"),
            serde_json::json!(null),
        ] {
            let mut m = minimal_tool_manifest();
            m["shm_mib"] = bad.clone();
            assert!(validate(SchemaKind::ManifestTool, &m).is_err(), "{bad}");
        }
    }

    #[test]
    fn capability_manifest_approval_tools_items() {
        use serde_json::json;
        let with = |items: Value| {
            let mut m = minimal_capability_manifest();
            m["approval_tools"] = items;
            validate(SchemaKind::ManifestCapability, &m)
        };
        assert!(with(json!([])).is_ok());
        assert!(with(json!(["*"])).is_ok());
        assert!(with(json!(["send_mail", "Echo-2"])).is_ok());
        assert!(with(json!(["a".repeat(64)])).is_ok());
        for bad in [
            json!(["kubeclaw/on_turn_pre"]),
            json!(["kubeclaw.on_turn_post"]),
            json!([""]),
            json!(["a".repeat(65)]),
            json!(["has.dot"]),
            json!(["has/slash"]),
            json!(["has space"]),
            json!(["a", "a"]),
            json!("*"),
        ] {
            assert!(with(bad.clone()).is_err(), "{bad} must be refused");
        }
        let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        assert!(with(json!(many)).is_err());
    }

    #[test]
    fn capability_manifest_upstream_shapes() {
        use serde_json::json;
        let with = |v: Value| {
            let mut m = minimal_capability_manifest();
            m["upstream"] = v;
            validate(SchemaKind::ManifestCapability, &m)
        };
        assert!(validate(SchemaKind::ManifestCapability, &minimal_capability_manifest()).is_ok(), "absent is fine");
        assert!(with(json!({"credential": "mcp-static"})).is_ok());
        assert!(with(json!({"credential": "a"})).is_ok());
        assert!(with(json!({"credential": "x".repeat(63)})).is_ok(), "63 is the limit");
        for (bad, why) in [
            (json!({}), "credential is required"),
            (json!({"credential": ""}), "empty"),
            (json!({"credential": "x".repeat(64)}), "over 63"),
            (json!({"credential": "a", "url": "https://x"}), "unknown member"),
            (json!({"credential": 7}), "non-string"),
            (json!("mcp-static"), "not an object"),
            (json!(null), "null"),
        ] {
            assert!(with(bad.clone()).is_err(), "{why}: {bad}");
        }
    }

    #[test]
    fn capability_manifest_tools_shapes() {
        use serde_json::json;
        let with = |v: Value| {
            let mut m = minimal_capability_manifest();
            m["tools"] = v;
            validate(SchemaKind::ManifestCapability, &m)
        };
        let pin = "a".repeat(64);
        for ok in [
            json!({}),
            json!({"allow": []}),
            json!({"allow": ["echo", "a-b_C9"]}),
            json!({"allow": ["x".repeat(64)]}),
            json!({"pins": {"echo": pin.clone()}}),
            json!({"descriptions": {"echo": "d"}}),
            json!({"descriptions": {"echo": "x".repeat(2048)}}),
            json!({"allow": ["echo"], "pins": {"echo": pin.clone()}, "descriptions": {"echo": "d"}}),
        ] {
            assert!(with(ok.clone()).is_ok(), "{ok}");
        }
        let many: Vec<String> = (0..257).map(|i| format!("t{i}")).collect();
        let many_pins: serde_json::Map<String, Value> = (0..257).map(|i| (format!("t{i}"), json!(pin.clone()))).collect();
        let many_desc: serde_json::Map<String, Value> = (0..257).map(|i| (format!("t{i}"), json!("d"))).collect();
        for (bad, why) in [
            (json!(null), "null"),
            (json!([]), "not an object"),
            (json!({"deny": ["x"]}), "unknown member"),
            (json!({"allow": ["*"]}), "no wildcard"),
            (json!({"allow": ["a b"]}), "space"),
            (json!({"allow": ["a/b"]}), "slash"),
            (json!({"allow": ["a.b"]}), "dot"),
            (json!({"allow": [""]}), "empty name"),
            (json!({"allow": ["x".repeat(65)]}), "name over 64"),
            (json!({"allow": ["echo", "echo"]}), "duplicate allow entry"),
            (json!({"allow": many}), "257 allow entries"),
            (json!({"allow": "echo"}), "allow is not an array"),
            (json!({"pins": {"echo": "A".repeat(64)}}), "upper-case hex"),
            (json!({"pins": {"echo": "a".repeat(63)}}), "63 hex"),
            (json!({"pins": {"echo": "a".repeat(65)}}), "65 hex"),
            (json!({"pins": {"echo": "g".repeat(64)}}), "non-hex"),
            (json!({"pins": {"a b": pin.clone()}}), "bad pin name"),
            (json!({"pins": Value::Object(many_pins)}), "257 pins"),
            (json!({"descriptions": {"echo": ""}}), "empty description"),
            (json!({"descriptions": {"echo": "x".repeat(2049)}}), "description over 2048"),
            (json!({"descriptions": {"a.b": "d"}}), "bad description name"),
            (json!({"descriptions": Value::Object(many_desc)}), "257 descriptions"),
        ] {
            assert!(with(bad.clone()).is_err(), "{why}: {bad}");
        }
        assert!(validate(SchemaKind::ManifestCapability, &minimal_capability_manifest()).is_ok(), "absent is fine");
    }

    #[test]
    fn capability_manifest_parallel_tools_items() {
        use serde_json::json;
        let with = |items: Value| {
            let mut m = minimal_capability_manifest();
            m["parallel_tools"] = items;
            validate(SchemaKind::ManifestCapability, &m)
        };
        assert!(validate(SchemaKind::ManifestCapability, &minimal_capability_manifest()).is_ok(), "absent is fine");
        assert!(with(json!([])).is_ok());
        assert!(with(json!(["*"])).is_ok());
        assert!(with(json!(["sleep", "Echo-2"])).is_ok());
        assert!(with(json!(["a".repeat(64)])).is_ok());
        let sixty_four: Vec<String> = (0..64).map(|i| format!("t{i}")).collect();
        assert!(with(json!(sixty_four)).is_ok(), "64 items");
        for bad in [
            json!(["kubeclaw/on_turn_pre"]),
            json!(["kubeclaw.on_turn_post"]),
            json!([""]),
            json!(["a/b"]),
            json!(["a.b"]),
            json!(["a".repeat(65)]),
            json!(["has space"]),
            json!(["a", "a"]),
            json!("*"),
            json!(null),
        ] {
            assert!(with(bad.clone()).is_err(), "{bad} must be refused");
        }
        let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        assert!(with(json!(many)).is_err(), "65 items");
    }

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

    /// Mutation that must make this fail: drop the `build_validator` call
    /// and only check the top-level `"type"`.
    #[test]
    fn validate_args_json_schema_rejects_a_schema_that_is_malformed_below_the_top_level() {
        let err = validate_args_json_schema(&serde_json::json!({
            "type": "object",
            "properties": { "x": { "type": "nope" } }
        }))
        .expect_err("a nested invalid \"type\" value must be rejected");
        assert!(err.contains("not a valid JSON Schema"), "got: {err}");
    }

    /// SSRF regression (security review, fix round 1): an admin-submitted
    /// `args_json_schema` whose `$ref` names an `http://` URL must be
    /// rejected WITHOUT the coordinator ever dialling it -- not "rejected
    /// after fetching it and finding it unusable". Binds a real listener on
    /// an ephemeral loopback port, points a `$ref` at it, and after calling
    /// `validate_args_json_schema` asserts BOTH that the schema was refused
    /// AND that the listener's accept queue is empty (`WouldBlock` on a
    /// non-blocking `accept()`) -- a completed TCP handshake would leave a
    /// connection sitting in that queue even though this test never calls
    /// `accept()` while `validate_args_json_schema` is running, so an empty
    /// queue is proof no connection was ever attempted, not merely that the
    /// server didn't explicitly accept one.
    ///
    /// Guarded against a regression *hanging* rather than failing: the
    /// compile call runs on its own thread, and the main thread bounds its
    /// wait with `recv_timeout`. `jsonschema` 0.26.2's `DefaultRetriever`
    /// resolves `http(s)://` via `reqwest::blocking::get` with NO timeout,
    /// so if a future regression reinstates it, the TCP handshake against
    /// this listener still completes (the kernel accepts it into the
    /// backlog on `listen()`'s say-so, independent of userspace ever
    /// calling `accept()`) but the HTTP response never arrives -- that
    /// blocking call would hang forever, and without this guard so would
    /// `cargo test`'s entire process.
    #[test]
    fn validate_args_json_schema_never_dials_out_for_an_external_http_ref() {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral loopback port");
        listener
            .set_nonblocking(true)
            .expect("set the listener non-blocking");
        let port = listener
            .local_addr()
            .expect("listener has a local addr")
            .port();

        let schema = serde_json::json!({
            "type": "object",
            "properties": { "x": { "$ref": format!("http://127.0.0.1:{port}/s.json") } }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(validate_args_json_schema(&schema));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5)).expect(
            "validate_args_json_schema must return within 5s -- external HTTP resolution \
                 must be disabled outright, not merely slow",
        );
        assert!(
            result.is_err(),
            "a schema with an external http $ref must be rejected, never resolved"
        );

        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Expected: no connection was ever attempted.
            }
            Ok(_) => panic!(
                "the coordinator must never dial an admin-submitted $ref (SSRF) -- a \
                 connection reached this listener"
            ),
            Err(e) => panic!("unexpected accept() error: {e}"),
        }
    }

    /// A `file://` ref to a real, valid, on-disk schema must also be
    /// rejected, not read -- the same `NoExternalResolution` retriever
    /// refuses every scheme, not just `http(s)`.
    #[test]
    fn validate_args_json_schema_rejects_a_file_ref_even_to_a_valid_schema() {
        let path = std::env::temp_dir().join(format!(
            "kubeclaw-proto-file-ref-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, serde_json::json!({"type": "object"}).to_string())
            .expect("write a valid schema file for the ref to point at");

        let schema = serde_json::json!({
            "type": "object",
            "properties": { "x": { "$ref": format!("file://{}", path.display()) } }
        });
        let result = validate_args_json_schema(&schema);

        let _ = std::fs::remove_file(&path);
        assert!(
            result.is_err(),
            "a file:// ref must be rejected, not read from disk, even when the file holds a \
             perfectly valid schema"
        );
    }

    /// Positive control for the two tests above: a purely internal
    /// `#/$defs/...` ref (never leaves the document being compiled, so it
    /// never reaches `NoExternalResolution` at all) must still work --
    /// proves the retriever swap didn't also break ordinary self-contained
    /// schemas.
    #[test]
    fn validate_args_json_schema_accepts_an_internal_defs_ref() {
        let schema = serde_json::json!({
            "type": "object",
            "$defs": { "name": { "type": "string" } },
            "properties": { "x": { "$ref": "#/$defs/name" } }
        });
        assert!(
            validate_args_json_schema(&schema).is_ok(),
            "an internal $defs ref must resolve without needing the retriever"
        );
    }

    #[test]
    fn args_schema_accepts_valid_and_reports_type_and_required_violations() {
        let s = ArgsSchema::compile(&serde_json::json!({
            "type": "object",
            "properties": { "n": { "type": "integer" } },
            "required": ["n"]
        }))
        .unwrap();
        assert!(s.errors(&serde_json::json!({"n": 1})).is_empty());
        let wrong = s.errors(&serde_json::json!({"n": "x"}));
        assert_eq!(wrong.len(), 1, "{wrong:?}");
        assert!(wrong[0].starts_with("/n:"), "{wrong:?}");
        let missing = s.errors(&serde_json::json!({}));
        assert!(missing[0].contains("required"), "{missing:?}");
    }

    #[test]
    fn args_schema_does_not_assert_format_even_for_a_draft_07_schema() {
        let s = ArgsSchema::compile(&serde_json::json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": { "u": { "type": "string", "format": "uri" } }
        }))
        .unwrap();
        let e = s.errors(&serde_json::json!({"u": "not a uri"}));
        assert!(e.is_empty(), "{e:?}");
        // Control: the type keyword of the same schema is still enforced.
        assert_eq!(s.errors(&serde_json::json!({"u": 1})).len(), 1);
    }

    #[test]
    fn args_schema_names_a_root_level_violation_as_root() {
        let s =
            ArgsSchema::compile(&serde_json::json!({"type":"object","required":["a"]})).unwrap();
        assert!(s.errors(&serde_json::json!({}))[0].starts_with("(root): "));
    }

    #[test]
    fn args_schema_empty_schema_accepts_anything_and_garbage_does_not_compile() {
        let any = ArgsSchema::compile(&serde_json::json!({})).unwrap();
        assert!(any.errors(&serde_json::json!({"a": [1, null]})).is_empty());
        assert!(ArgsSchema::compile(&serde_json::json!({"type": "nope"})).is_err());
    }

    #[test]
    fn args_schema_refuses_an_external_ref_at_compile_time() {
        let r = ArgsSchema::compile(&serde_json::json!({
            "type": "object",
            "properties": { "x": { "$ref": "http://127.0.0.1:1/s.json" } }
        }));
        assert!(r.is_err());
    }
}

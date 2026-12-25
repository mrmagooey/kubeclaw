//! Wire contracts for KubeClaw v2: the channel gRPC protocol and every JSON Schema.

// `ChannelMsg::Payload::Inbound` crossed clippy's 200-byte variant-size threshold when `native_message_id` was added;
// boxing it would change every construction site of the wire type for no runtime gain (one message per stream item).
#[allow(clippy::result_large_err, clippy::large_enum_variant)]
pub mod channel {
    tonic::include_proto!("kubeclaw.channel.v1");
}

// Re-exported so an adapter author depends on exactly the tonic/prost versions the generated code was built with.
pub use prost;
pub use tonic;

#[cfg(feature = "schemas")]
mod schema;
#[cfg(feature = "schemas")]
pub mod schema_subset;
#[cfg(feature = "schemas")]
pub use schema::{
    manifest_document, validate, validate_args_json_schema, ArgsSchema, CompileError, SchemaError,
    SchemaKind,
};

/// HTTP header carrying a workload's capability token to the broker.
///
/// Declared here, in the crate both sides depend on, because it is a
/// contract between two processes. It previously lived as a private
/// const in each of `kubeclaw-broker` and `tool-http-get`; they drifted,
/// the tool sent `Authorization: Bearer` while the broker read this
/// header and stripped `Authorization`, and every credentialled request
/// 401'd. Only an end-to-end cluster run caught it. One definition makes
/// that a compile error instead.
///
/// This is the source of truth for **first-party** components only —
/// anything in this workspace that speaks this header should import it
/// from here, full stop. `reference/tool-http-get` deliberately does not:
/// it exists to model what a *third-party* tool author has to do, and a
/// tool author does not need to depend on `kubeclaw-proto` (channel-adapter
/// authors do, see docs/channel-adapter-guide.md "Consuming the contract").
/// Tool authors get this value from published documentation and hardcode it,
/// so the reference tool hardcodes it too, on purpose, with its own comment
/// saying so. If
/// you're tempted to "fix" that tool by making it import this constant,
/// don't — that would quietly hide how much of the contract is actually
/// discoverable from outside this repo.
pub const TOKEN_HEADER: &str = "x-kubeclaw-token";

/// Catalog id of the operator entry fronting the workload gateway (spec §4.5).
/// Defined once here; the coordinator's admin validation and gateway code
/// both import it. Deliberately a SEPARATE concept from the broker's
/// `GATEWAY_AUDIENCE` (the `aud` of a delegation token): the two merely share a
/// string today, and neither may be derived from the other.
pub const GATEWAY_CATALOG_ID: &str = "kubeclaw-gateway";

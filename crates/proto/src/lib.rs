//! Wire contracts for KubeClaw v2: the channel gRPC protocol and every JSON Schema.

#[allow(clippy::result_large_err)]
pub mod channel {
    tonic::include_proto!("kubeclaw.channel.v1");
}

mod schema;
pub use schema::{validate, SchemaError, SchemaKind};

/// HTTP header carrying a workload's capability token to the broker.
///
/// Declared here, in the crate both sides depend on, because it is a
/// contract between two processes. It previously lived as a private
/// const in each of `kubeclaw-broker` and `tool-http-get`; they drifted,
/// the tool sent `Authorization: Bearer` while the broker read this
/// header and stripped `Authorization`, and every credentialled request
/// 401'd. Only an end-to-end cluster run caught it. One definition makes
/// that a compile error instead.
pub const TOKEN_HEADER: &str = "x-kubeclaw-token";

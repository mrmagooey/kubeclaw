//! Wire contracts for KubeClaw v2: the channel gRPC protocol and every JSON Schema.

#[allow(clippy::result_large_err)]
pub mod channel {
    tonic::include_proto!("kubeclaw.channel.v1");
}

mod schema;
pub use schema::{validate, SchemaError, SchemaKind};

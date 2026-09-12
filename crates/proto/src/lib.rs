//! Wire contracts for KubeClaw v2: the channel gRPC protocol and every JSON Schema.

pub mod channel {
    tonic::include_proto!("kubeclaw.channel.v1");
}

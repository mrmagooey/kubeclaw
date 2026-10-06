//! A deliberately non-conforming channel adapter fixture, used only to prove
//! the harness's check 2 (`native_identity_unnamespaced`) can actually fail
//! and keeps failing -- a permanent guard against that check silently
//! rotting into an always-pass, rather than something verified once by hand
//! (via a temporary sabotage-and-revert of the real reference adapter) and
//! then left unenforced.
//!
//! This implements nothing but the gRPC wire protocol: it dials the
//! coordinator, sends a valid `Register`, then sends one `Inbound` whose
//! `native_identity` already carries the coordinator's own
//! `channel:<instance_id>` prefix (`"channel:U1"`), exactly the shape spec
//! §4.5 forbids -- the coordinator, never the adapter, applies that prefix.
//! (Not merely a `:`-bearing id: check 2 only rejects that specific
//! pre-applied prefix, not every native id format that happens to contain
//! `:` or `/`, such as a Matrix mxid.) Check 2 needs no HTTP surface (or
//! any other adapter feature) to be exercised, so this stub has none.
//!
//! Usage: `nonconforming-identity-stub <coordinator-addr>`, e.g.
//! `nonconforming-identity-stub http://127.0.0.1:9000`. Driven by
//! `conformance/channel/tests/nonconforming_stub.rs`.

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, ChannelMsg, Features, Inbound,
    Register,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{metadata::MetadataValue, Request};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .expect("usage: nonconforming-identity-stub <coordinator-addr>");

    let channel = tonic::transport::Channel::from_shared(addr)?
        .connect()
        .await?;
    let mut client = ChannelServiceClient::new(channel);

    let register = Register {
        instance_id: "nonconforming-stub".to_string(),
        channel_type: "stub".to_string(),
        version: "0.0.0".to_string(),
        features: Some(Features {
            streaming: false,
            attachments: false,
            threads: false,
            reactions: false,
            max_message_bytes: 65_536,
            ..Default::default()
        }),
    };

    // The one deliberate violation: a native_identity that already carries
    // the coordinator's own channel:<instance_id> prefix.
    let bad_inbound = Inbound {
        conversation_ref: "C-stub".to_string(),
        native_identity: "channel:U1".to_string(),
        text: "hello from a non-conforming stub".to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: "stub-1".to_string(),
        ts: 0,
        signed_payload: Vec::new(),
        signed_request: None,
        control: 0,
    };

    let (tx, rx) = mpsc::channel::<ChannelMsg>(4);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(register)),
    })
    .await?;
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(bad_inbound)),
    })
    .await?;

    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("stub-credential")?);

    let mut inbound = client.session(req).await?.into_inner();
    // Drain (and ignore) whatever the coordinator sends back. `tx` stays
    // alive in this scope for as long as the process runs, so the request
    // stream never closes on its own -- this fixture is killed externally
    // by the test once the harness has had time to record its Finding.
    while let Ok(Some(_)) = inbound.message().await {}
    drop(tx);
    Ok(())
}

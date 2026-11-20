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
//! Usage: `nonconforming-identity-stub <coordinator-addr> [malformed-cancel]`, e.g.
//! `nonconforming-identity-stub http://127.0.0.1:9000`. Driven by
//! `conformance/channel/tests/nonconforming_stub.rs`.
//!
//! With `bad-retraction` it sends a `MessageRetracted` with an EMPTY id, then a well-formed Inbound from a Register that did not
//! declare `retractions` (the retraction advisory must warn on both).
//!
//! With the optional `malformed-cancel` mode it instead sends two CONTROL inbounds (G5a): a CANCEL
//! that carries an attachment (violates `cancel_control_wellformed`) and a well-formed CANCEL whose
//! `native_identity` is pre-namespaced (violates check 2 on a control inbound too).

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, AttachmentRef, ChannelMsg, Control,
    Features, Inbound, MessageRetracted, Register,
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
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    };

    // `bad-retraction`: a MessageRetracted with an EMPTY id, then a well-formed Inbound, from a Register that did not declare
    // `retractions` (the retraction advisory must WARN on both, and must never fail the run).
    let bad_retraction = std::env::args().nth(2).as_deref() == Some("bad-retraction");

    let inbounds = if bad_retraction {
        // a conforming identity, so check 2 passes
        vec![Inbound {
            native_identity: "U1".into(),
            ..bad_inbound.clone()
        }]
    } else if std::env::args().nth(2).as_deref() == Some("malformed-cancel") {
        let cancel = Inbound {
            text: String::new(),
            idempotency_key: String::new(),
            control: Control::Cancel as i32,
            ..bad_inbound.clone()
        };
        vec![
            // A CANCEL must carry no attachments.
            Inbound {
                native_identity: "U1".to_string(),
                attachments: vec![AttachmentRef {
                    uri: "blob:sha256:aa".to_string(),
                    name: String::new(),
                    mime: "text/plain".to_string(),
                    size: 1,
                    sha256: "aa".to_string(),
                }],
                ..cancel.clone()
            },
            // Well-formed, but names its sender with the coordinator's own prefix.
            cancel,
        ]
    } else {
        vec![bad_inbound]
    };

    let (tx, rx) = mpsc::channel::<ChannelMsg>(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(register)),
    })
    .await?;
    // Sent BEFORE the Inbound: the harness cuts the session off after the first message (the forced drop of check 5).
    if bad_retraction {
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
                conversation_ref: "C-stub".into(),
                native_message_id: String::new(),
            })),
        })
        .await?;
    }

    for inbound in inbounds {
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(inbound)),
        })
        .await?;
    }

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

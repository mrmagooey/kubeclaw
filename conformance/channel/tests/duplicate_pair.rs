//! The forced-drop message's resend is answered the way the real coordinator answers an already-recorded key:
//! `OutboundStart` (the key, origin REPLY) then `OutboundEnd` with error `duplicate_delivery`, never a second
//! reply. Speaks raw gRPC to the harness, so it needs no adapter.

use std::time::Duration;

use kubeclaw_conformance_channel::{run_channel_suite_with, Scheme};
use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, ChannelMsg,
    Features, Inbound, OutboundOrigin, Register,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{metadata::MetadataValue, Request};

fn inbound(key: &str) -> Inbound {
    Inbound {
        conversation_ref: "C".to_string(),
        native_identity: "U1".to_string(),
        text: "hello".to_string(),
        idempotency_key: key.to_string(),
        ..Default::default()
    }
}

/// Registers, sends `key`, and returns the coordinator frames received until the stream ends (or `limit` frames).
async fn session(
    addr: std::net::SocketAddr,
    key: &str,
    limit: usize,
) -> Vec<coordinator_msg::Payload> {
    let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .expect("connect to the harness");
    let mut client = ChannelServiceClient::new(channel);
    let (tx, rx) = mpsc::channel::<ChannelMsg>(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: "dup-pair".to_string(),
            channel_type: "stub".to_string(),
            version: "0.0.0".to_string(),
            features: Some(Features::default()),
        })),
    })
    .await
    .unwrap();
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(inbound(key))),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(
        "x-kubeclaw-channel-credential",
        MetadataValue::try_from("c").unwrap(),
    );
    let mut stream = client.session(req).await.unwrap().into_inner();
    let mut frames = vec![];
    while frames.len() < limit {
        match tokio::time::timeout(Duration::from_secs(3), stream.message()).await {
            Ok(Ok(Some(m))) => frames.extend(m.payload),
            _ => break,
        }
    }
    drop(tx);
    frames
}

#[tokio::test(flavor = "multi_thread")]
async fn the_resend_of_the_forced_drop_message_gets_the_duplicate_pair() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let suite = tokio::spawn(run_channel_suite_with(listener, Scheme::None, |_| async {
        false
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // First delivery: Registered, then the cut-off (Start only, stream closes).
    let first = session(addr, "k-dup", 10).await;
    assert!(
        first
            .iter()
            .all(|f| !matches!(f, coordinator_msg::Payload::OutboundEnd(_))),
        "the cut-off turn never ends: {first:?}"
    );

    // The resend: Registered, Start(key, REPLY), End(duplicate_delivery) -- and nothing else.
    let second = session(addr, "k-dup", 3).await;
    let mut it = second.into_iter();
    assert!(matches!(
        it.next(),
        Some(coordinator_msg::Payload::Registered(_))
    ));
    let start = match it.next() {
        Some(coordinator_msg::Payload::OutboundStart(s)) => s,
        other => panic!("expected OutboundStart, got {other:?}"),
    };
    assert_eq!(start.idempotency_key, "k-dup");
    assert_eq!(start.origin, OutboundOrigin::OriginReply as i32);
    match it.next() {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            assert_eq!(e.turn_id, start.turn_id);
            assert_eq!(e.error.expect("error").code, "duplicate_delivery");
            assert!(e.text.is_empty());
        }
        other => panic!("expected OutboundEnd, got {other:?}"),
    }
    suite.abort();
}

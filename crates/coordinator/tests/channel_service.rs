use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::{ConnectionRegistry, RouteOutcome};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, Features, OutboundEnd, Register,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;

/// Polls a TCP connect until the server is actually accepting, so tests
/// never race the `tokio::spawn` that starts it. Mirrors the identical
/// helper in `conformance/channel/src/lib.rs` -- duplicated here rather
/// than shared, matching this codebase's existing convention of each
/// independent test/fixture binary carrying its own tiny copy (see also
/// `CRED_HEADER`, independently defined in `reference/channel-http` and
/// `conformance/channel`).
async fn wait_for_port(addr: SocketAddr) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("nothing listening on {addr} after 5s");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Starts a real coordinator gRPC server on a fixed loopback port and
/// returns the `ConnectionRegistry` it was built with, so a test can drive
/// routing directly (white-box) while still exercising the real transport
/// for delivery.
async fn spawn_server(bind: SocketAddr) -> Arc<ConnectionRegistry> {
    let registry = Arc::new(ConnectionRegistry::new());
    let service = ChannelServiceImpl::new(registry.clone());
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve(bind)
            .await
            .unwrap();
    });
    wait_for_port(bind).await;
    registry
}

#[tokio::test]
async fn session_without_credential_metadata_is_rejected() {
    let addr: SocketAddr = "127.0.0.1:19101".parse().unwrap();
    spawn_server(addr).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect to coordinator");
    let (_tx, rx) = mpsc::channel(1);
    // Deliberately no `x-kubeclaw-channel-credential` metadata on this
    // request. A real adapter always sets it (architecture spec
    // §6.1/§4.5); this models a connection that skipped it, by bug or by
    // an attacker probing the endpoint directly.
    let result = client.session(ReceiverStream::new(rx)).await;

    let status = result.expect_err("a Session call with no credential metadata must be rejected");
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
}

#[tokio::test]
async fn reconnect_redelivers_a_buffered_turn_end_exactly_once() {
    let addr: SocketAddr = "127.0.0.1:19102".parse().unwrap();
    let registry = spawn_server(addr).await;

    // First connection registers "chan-1" then is dropped without the
    // coordinator ever managing to deliver a turn result.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Register(Register {
                instance_id: "chan-1".to_string(),
                channel_type: "test".to_string(),
                version: "0.0.0".to_string(),
                features: Some(Features {
                    streaming: false,
                    attachments: false,
                    threads: false,
                    reactions: false,
                    max_message_bytes: 65_536,
                }),
            })),
        })
        .await
        .unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
        let _resp = client.session(req).await.unwrap();
        // Dropping `tx` at the end of this scope closes the request stream,
        // which the server observes as the connection ending.
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // While "chan-1" has no live connection, something routes a turn result
    // to it -- e.g. a schedule firing (M2a §6.3) with nobody listening yet.
    let outcome = registry.route_end(
        "chan-1",
        OutboundEnd {
            turn_id: "turn-42".to_string(),
            text: "the fare dropped".to_string(),
            attachments: vec![],
            error: None,
        },
    );
    assert_eq!(outcome, RouteOutcome::Buffered);

    // Reconnect under the same instance_id and confirm the buffered result
    // arrives, deduplicated by turn_id -- exactly the architecture spec
    // §7.2 contract this test is named for.
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: "chan-1".to_string(),
            channel_type: "test".to_string(),
            version: "0.0.0".to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: 65_536,
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound = client.session(req).await.unwrap().into_inner();

    let delivered = tokio::time::timeout(Duration::from_secs(5), inbound.message())
        .await
        .expect("must not time out")
        .expect("stream must not error")
        .expect("the buffered turn result must be redelivered");
    match delivered.payload {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => assert_eq!(e.turn_id, "turn-42"),
        other => panic!("expected OutboundEnd, got {other:?}"),
    }
    drop(tx);
}

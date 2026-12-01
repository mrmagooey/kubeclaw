//! `ChannelLink` against an in-process tonic `ChannelService` server.

use std::path::Path;
use std::time::{Duration, Instant};

use kubeclaw_channel_sdk::{Backoff, ChannelLink, LinkConfig, CREDENTIAL_HEADER, INSTANCE_HEADER};
use kubeclaw_proto::channel::channel_service_server::{ChannelService, ChannelServiceServer};
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Inbound, Register, Registered,
};
use kubeclaw_proto::tonic::{self, Request, Response, Status, Streaming};
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tokio_stream::{Stream, StreamExt};

/// One session as the server saw it, with the controls to answer or end it.
struct Session {
    credential: Option<String>,
    instance: Option<String>,
    /// Frames the client sent, in order.
    frames: mpsc::UnboundedReceiver<ChannelMsg>,
    /// Frames to the client; dropping it closes the stream cleanly.
    to_client: mpsc::Sender<Result<CoordinatorMsg, Status>>,
}

struct Server {
    sessions: mpsc::UnboundedSender<Session>,
}

#[tonic::async_trait]
impl ChannelService for Server {
    type SessionStream =
        std::pin::Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send>>;

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let get = |k: &str| {
            request
                .metadata()
                .get(k)
                .map(|v| v.to_str().unwrap().to_string())
        };
        let (credential, instance) = (get(CREDENTIAL_HEADER), get(INSTANCE_HEADER));
        let mut inbound = request.into_inner();
        let (ftx, frames) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            // Dropping `inbound` (when the test drops its `Session`) resets the stream, as a real coordinator does on exit.
            loop {
                tokio::select! {
                    _ = ftx.closed() => break,
                    m = inbound.next() => match m {
                        Some(Ok(m)) => { let _ = ftx.send(m); }
                        _ => break,
                    },
                }
            }
        });
        let (to_client, rx) = mpsc::channel(16);
        let _ = self.sessions.send(Session {
            credential,
            instance,
            frames,
            to_client,
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn delete_conversation(
        &self,
        _: Request<kubeclaw_proto::channel::DeleteConversationRequest>,
    ) -> Result<Response<kubeclaw_proto::channel::DeleteConversationResponse>, Status> {
        Err(Status::unimplemented("not part of this fake"))
    }

    async fn history(
        &self,
        _: Request<kubeclaw_proto::channel::HistoryRequest>,
    ) -> Result<Response<kubeclaw_proto::channel::HistoryResponse>, Status> {
        Err(Status::unimplemented("not part of this fake"))
    }
}

async fn serve() -> (String, mpsc::UnboundedReceiver<Session>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let (sessions, rx) = mpsc::unbounded_channel();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ChannelServiceServer::new(Server { sessions }))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    (addr, rx)
}

fn register() -> Register {
    Register {
        instance_id: "inst-1".into(),
        channel_type: "test".into(),
        ..Default::default()
    }
}

fn credential(dir: &Path, value: &str) -> std::path::PathBuf {
    let p = dir.join("credential");
    std::fs::write(&p, value).unwrap();
    p
}

fn quick() -> Backoff {
    Backoff::new(Duration::from_millis(40)).initial(Duration::from_millis(10))
}

async fn next<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("timed out")
        .expect("channel closed")
}

async fn first_frame(s: &mut Session) -> ChannelMsg {
    next(&mut s.frames).await
}

fn is_register(m: &ChannelMsg) -> bool {
    matches!(m.payload, Some(channel_msg::Payload::Register(_)))
}

#[tokio::test]
async fn register_is_first_the_credential_is_trimmed_and_server_frames_reach_the_callback() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg =
        LinkConfig::new(addr, credential(dir.path(), "secret-1\n"), register()).backoff(quick());
    let (link, sender) = ChannelLink::new(cfg);
    let (got_tx, mut got) = mpsc::unbounded_channel();
    link.spawn(move |m| {
        let got_tx = got_tx.clone();
        async move {
            let _ = got_tx.send(m);
        }
    });
    sender
        .send_inbound(Inbound {
            text: "hi".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut s = next(&mut sessions).await;
    assert_eq!(s.credential.as_deref(), Some("secret-1"));
    assert_eq!(
        s.instance, None,
        "the instance header is sent only when set"
    );
    let f = first_frame(&mut s).await;
    assert!(is_register(&f), "Register is the first frame: {f:?}");
    assert!(matches!(
        first_frame(&mut s).await.payload,
        Some(channel_msg::Payload::Inbound(i)) if i.text == "hi"
    ));

    s.to_client
        .send(Ok(CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::Registered(Registered {
                instance_id: "inst-1".into(),
                ..Default::default()
            })),
        }))
        .await
        .unwrap();
    let m = next(&mut got).await;
    assert!(
        matches!(m.payload, Some(coordinator_msg::Payload::Registered(r)) if r.instance_id == "inst-1")
    );
}

#[tokio::test]
async fn the_instance_header_is_sent_when_set() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = LinkConfig::new(addr, credential(dir.path(), "c"), register())
        .instance_header("inst-9")
        .backoff(quick());
    let (link, _sender) = ChannelLink::new(cfg);
    link.spawn(|_| async {});
    let s = next(&mut sessions).await;
    assert_eq!(s.instance.as_deref(), Some("inst-9"));
    assert_eq!(s.credential.as_deref(), Some("c"));
}

#[tokio::test]
async fn every_reconnect_re_reads_the_credential_and_registers_first_and_the_outbox_survives() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let path = credential(dir.path(), "one");
    // A wait long enough to queue a frame while disconnected.
    let b = Backoff::new(Duration::from_millis(300)).initial(Duration::from_millis(300));
    let (link, sender) = ChannelLink::new(LinkConfig::new(addr, &path, register()).backoff(b));
    link.spawn(|_| async {});

    let mut s1 = next(&mut sessions).await;
    assert_eq!(s1.credential.as_deref(), Some("one"));
    assert!(is_register(&first_frame(&mut s1).await));

    // Rotate the credential, drop the session with an error, queue a frame while the link is down.
    std::fs::write(&path, "two").unwrap();
    s1.to_client
        .send(Err(Status::internal("boom")))
        .await
        .unwrap();
    drop(s1);
    // Let the dead session's outbound stream wind down (a frame it was already polling for is the one that can be lost),
    // still well inside the 300 ms wait before the next attempt.
    tokio::time::sleep(Duration::from_millis(100)).await;
    sender
        .send_inbound(Inbound {
            text: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut s2 = next(&mut sessions).await;
    assert_eq!(
        s2.credential.as_deref(),
        Some("two"),
        "re-read on the new attempt"
    );
    assert!(
        is_register(&first_frame(&mut s2).await),
        "Register first on the second session too"
    );
    assert!(matches!(
        first_frame(&mut s2).await.payload,
        Some(channel_msg::Payload::Inbound(i)) if i.text == "queued"
    ));
}

#[tokio::test]
async fn an_unreadable_credential_file_is_an_attempt_error_not_a_crash() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late");
    let (link, _s) = ChannelLink::new(LinkConfig::new(addr, &path, register()).backoff(quick()));
    link.spawn(|_| async {});
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        sessions.try_recv().is_err(),
        "nothing connects without a credential"
    );
    std::fs::write(&path, "now-here").unwrap();
    assert_eq!(
        next(&mut sessions).await.credential.as_deref(),
        Some("now-here")
    );
}

/// Fails `errors` sessions in a row, then closes one cleanly; returns the wait between that clean close and the next connect.
async fn wait_after_clean_close(backoff: Backoff, errors: usize) -> Duration {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, _s) = ChannelLink::new(
        LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(backoff),
    );
    link.spawn(|_| async {});
    for _ in 0..errors {
        let s = next(&mut sessions).await;
        s.to_client
            .send(Err(Status::internal("boom")))
            .await
            .unwrap();
    }
    let s = next(&mut sessions).await;
    drop(s); // a clean close: the server ends the response stream
    let closed = Instant::now();
    let _next = next(&mut sessions).await;
    closed.elapsed()
}

#[tokio::test]
async fn a_clean_close_resets_the_backoff_only_when_configured() {
    // Four failures walk the wait to 400 ms (50, 100, 200, 400); the clean close's own wait is then 800 ms, or 50 ms after a reset.
    let plain = Backoff::new(Duration::from_secs(2)).initial(Duration::from_millis(50));
    let reset = plain.reset_on_clean_close();
    let without = wait_after_clean_close(plain, 4).await;
    let with = wait_after_clean_close(reset, 4).await;
    assert!(
        without >= Duration::from_millis(790),
        "no reset: {without:?}"
    );
    assert!(with < Duration::from_millis(400), "reset: {with:?}");
}

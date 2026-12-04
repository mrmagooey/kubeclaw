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

fn registered() -> CoordinatorMsg {
    CoordinatorMsg {
        payload: Some(coordinator_msg::Payload::Registered(Registered {
            instance_id: "inst-1".into(),
            ..Default::default()
        })),
    }
}

fn inbound_text(m: &ChannelMsg) -> Option<&str> {
    match &m.payload {
        Some(channel_msg::Payload::Inbound(i)) => Some(i.text.as_str()),
        _ => None,
    }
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
    // The outbox is released by the coordinator's first frame.
    s.to_client.send(Ok(registered())).await.unwrap();
    assert!(matches!(
        first_frame(&mut s).await.payload,
        Some(channel_msg::Payload::Inbound(i)) if i.text == "hi"
    ));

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

    // Rotate the credential, fail the session before its first frame, queue a frame while the link is down. The dead session
    // never pulled from the outbox (it waits for the coordinator's first frame), so nothing is lost and no pause is needed.
    std::fs::write(&path, "two").unwrap();
    s1.to_client
        .send(Err(Status::internal("boom")))
        .await
        .unwrap();
    drop(s1);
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
    s2.to_client.send(Ok(registered())).await.unwrap();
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
    // The first session the server ever sees carries the credential written LATER: nothing connected without one.
    std::fs::write(&path, "now-here").unwrap();
    assert_eq!(
        next(&mut sessions).await.credential.as_deref(),
        Some("now-here")
    );
}

/// How a session ends in [`wait_after`].
#[derive(Clone, Copy)]
enum Finale {
    /// The server closes the stream cleanly without a frame.
    CleanClose,
    /// The server answers `Registered` (the client's handler sees it), then fails the stream.
    FrameThenError,
}

/// Fails `errors` sessions in a row (no frame), then ends one as `finale` says; returns the wait between that session's end and
/// the next connect.
async fn wait_after(backoff: Backoff, errors: usize, finale: Finale) -> Duration {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, _s) = ChannelLink::new(
        LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(backoff),
    );
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    link.spawn(move |m| {
        let _ = seen_tx.send(m);
        async {}
    });
    for _ in 0..errors {
        let s = next(&mut sessions).await;
        s.to_client
            .send(Err(Status::internal("boom")))
            .await
            .unwrap();
    }
    let s = next(&mut sessions).await;
    let closed = match finale {
        Finale::CleanClose => {
            drop(s); // the server ends the response stream
            Instant::now()
        }
        Finale::FrameThenError => {
            s.to_client.send(Ok(registered())).await.unwrap();
            next(&mut seen).await; // the client has handled the frame
            tokio::time::sleep(Duration::from_millis(1100)).await; // and the session stays up past the minimum life
            s.to_client
                .send(Err(Status::internal("boom")))
                .await
                .unwrap();
            Instant::now()
        }
    };
    let _next = next(&mut sessions).await;
    closed.elapsed()
}

/// Four failures walk the wait to 400 ms (50, 100, 200, 400): the next session's own end is followed by 800 ms, or by 50 ms after
/// a reset. The bounds are relative to the no-reset case, so a slow host moves both.
fn assert_reset(without: Duration, with: Duration) {
    assert!(
        without >= Duration::from_millis(790),
        "no reset: {without:?}"
    );
    assert!(
        with + Duration::from_millis(300) < without,
        "reset: {with:?} against no reset {without:?}"
    );
}

#[tokio::test]
async fn a_clean_close_resets_the_backoff_only_when_configured() {
    let plain = Backoff::new(Duration::from_secs(2)).initial(Duration::from_millis(50));
    let reset = plain.reset_on_clean_close();
    let without = wait_after(plain, 4, Finale::CleanClose).await;
    let with = wait_after(reset, 4, Finale::CleanClose).await;
    assert_reset(without, with);
}

#[tokio::test]
async fn a_session_that_received_a_frame_resets_the_backoff_by_default() {
    let plain = Backoff::new(Duration::from_secs(2)).initial(Duration::from_millis(50));
    // Same backoff: only the session differs. A clean close with no frame does not reset; a session that got `Registered` does.
    let without = wait_after(plain, 4, Finale::CleanClose).await;
    let worked = wait_after(plain, 4, Finale::FrameThenError).await;
    assert_reset(without, worked);
}

#[tokio::test]
async fn a_refused_session_loses_no_queued_frame() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, sender) = ChannelLink::new(
        LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(quick()),
    );
    for t in ["one", "two"] {
        sender
            .send_inbound(Inbound {
                text: t.into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    link.spawn(|_| async {});
    // The coordinator refuses the Register: an error instead of `Registered`.
    let mut refused = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut refused).await));
    refused
        .to_client
        .send(Err(Status::unauthenticated("bad credential")))
        .await
        .unwrap();
    // The next session gets both frames, in order, after its Register.
    let mut s = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s).await));
    s.to_client.send(Ok(registered())).await.unwrap();
    assert_eq!(inbound_text(&first_frame(&mut s).await), Some("one"));
    assert_eq!(inbound_text(&first_frame(&mut s).await), Some("two"));
}

#[tokio::test]
async fn a_frame_queued_between_sessions_goes_to_the_next_session_not_the_ended_one() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    // A long wait between sessions: the frame is queued while the first session's request body is still open on the server.
    let b = Backoff::new(Duration::from_millis(300)).initial(Duration::from_millis(300));
    let (link, sender) =
        ChannelLink::new(LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(b));
    link.spawn(|_| async {});

    let mut s1 = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s1).await));
    s1.to_client.send(Ok(registered())).await.unwrap();
    // The coordinator ends the session cleanly. `s1.frames` stays alive, so the server keeps reading the request body: a stream
    // that kept pulling from the outbox would deliver the next frame to it.
    let Session {
        frames: mut s1_frames,
        to_client,
        ..
    } = s1;
    drop(to_client);

    let mut s2 = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s2).await));
    // Between the sessions: the second one has registered but the coordinator has not answered, so the outbox is idle.
    sender
        .send_inbound(Inbound {
            text: "between".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    s2.to_client.send(Ok(registered())).await.unwrap();
    assert_eq!(inbound_text(&first_frame(&mut s2).await), Some("between"));
    while let Ok(m) = s1_frames.try_recv() {
        assert!(
            inbound_text(&m).is_none(),
            "the ended session's stream consumed a frame: {m:?}"
        );
    }
}

#[tokio::test]
async fn the_outbox_is_held_until_the_coordinators_first_frame() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, sender) = ChannelLink::new(
        LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(quick()),
    );
    link.spawn(|_| async {});
    let mut s = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s).await));
    sender
        .send_inbound(Inbound {
            text: "held".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    // A negative: nothing arrives before `Registered` (bounded wait, then the positive control below).
    assert!(
        tokio::time::timeout(Duration::from_millis(300), s.frames.recv())
            .await
            .is_err(),
        "no frame before the coordinator's first frame"
    );
    s.to_client.send(Ok(registered())).await.unwrap();
    assert_eq!(inbound_text(&first_frame(&mut s).await), Some("held"));
}

#[tokio::test]
async fn run_until_returns_when_the_shutdown_future_completes() {
    // While a session is open and idle.
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, sender) = ChannelLink::new(
        LinkConfig::new(addr.clone(), credential(dir.path(), "c"), register()).backoff(quick()),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = link.spawn_until(|_| async {}, async {
        let _ = stopped.await;
    });
    let mut s = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s).await));
    s.to_client.send(Ok(registered())).await.unwrap();
    assert!(!task.is_finished());
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run_until must return on shutdown")
        .unwrap();
    assert!(
        sender.send_inbound(Inbound::default()).await.is_err(),
        "the link is gone"
    );

    // While waiting between sessions (nothing listens, a long backoff).
    let dir = tempfile::tempdir().unwrap();
    let dead = "http://127.0.0.1:1".to_string();
    let b = Backoff::new(Duration::from_secs(600)).initial(Duration::from_secs(600));
    let (link, _sender) =
        ChannelLink::new(LinkConfig::new(dead, credential(dir.path(), "c"), register()).backoff(b));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = link.spawn_until(|_| async {}, async {
        let _ = stopped.await;
    });
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("a shutdown during the backoff sleep must stop the link")
        .unwrap();
}

#[tokio::test]
async fn a_running_handler_finishes_before_the_link_stops() {
    let (addr, mut sessions) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (link, _sender) = ChannelLink::new(
        LinkConfig::new(addr, credential(dir.path(), "c"), register()).backoff(quick()),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let task = link.spawn_until(
        move |_| {
            let (entered_tx, done_tx) = (entered_tx.clone(), done_tx.clone());
            async move {
                let _ = entered_tx.send(());
                tokio::time::sleep(Duration::from_millis(200)).await;
                let _ = done_tx.send(());
            }
        },
        async {
            let _ = stopped.await;
        },
    );
    let mut s = next(&mut sessions).await;
    assert!(is_register(&first_frame(&mut s).await));
    s.to_client.send(Ok(registered())).await.unwrap();
    next(&mut entered).await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        done_rx.try_recv().is_ok(),
        "the handler that was running completed before the link returned"
    );
}

#[tokio::test]
async fn shutdown_during_a_connect_to_a_coordinator_that_never_answers_returns_promptly() {
    // Accepts TCP and never speaks HTTP/2: the connect (HTTP/2 handshake) hangs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let mut socks = Vec::new();
        loop {
            if let Ok((sock, _)) = listener.accept().await {
                socks.push(sock);
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let (link, _sender) = ChannelLink::new(LinkConfig::new(
        addr,
        credential(dir.path(), "c"),
        register(),
    ));
    let started = Instant::now();
    link.run_until(|_| async {}, tokio::time::sleep(Duration::from_millis(100)))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    held.abort();
}

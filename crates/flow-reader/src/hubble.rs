//! The Hubble Observer client over the agent's Unix socket, and the loop that keeps a `GetFlows` stream open.
//!
//! The agent serves the Observer gRPC API on `/var/run/cilium/hubble.sock` (mode `srw-rw---- root root`, hence the reader runs as
//! root). tonic dials it through [`tonic::transport::Endpoint::connect_with_connector`] with a connector that opens a
//! [`tokio::net::UnixStream`]; the endpoint URI is a placeholder that is never resolved.

use crate::metrics::Metrics;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;
use tonic::transport::{Channel, Endpoint, Uri};

/// The generated protobuf and gRPC types (vendored from Cilium v1.20.1, see `proto/SOURCE`).
#[allow(clippy::all, clippy::pedantic, clippy::nursery)]
pub mod proto {
    pub mod flow {
        tonic::include_proto!("flow");
    }
    pub mod relay {
        tonic::include_proto!("relay");
    }
    pub mod observer {
        tonic::include_proto!("observer");
    }
}

pub use proto::flow::{Flow, FlowFilter, TrafficDirection, Verdict};
use proto::observer::{observer_client::ObserverClient, GetFlowsRequest};

/// A dial that takes longer than this fails (and is retried with backoff).
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// The first retry waits this long.
pub const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Retries never wait longer than this (a missing socket or a restarting agent costs one dial per 30 s at worst).
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A stream that stayed open this long counts as healthy: the next failure starts from [`INITIAL_BACKOFF`] again.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(10);
/// Default for how long dialling may fail continuously before the reader exits (see [`Unreachable`]).
pub const EXIT_AFTER: Duration = Duration::from_secs(60);

/// No dial succeeded for the configured time. The pod mounts only the socket FILE, a bind mount that pins the inode it saw at start;
/// the Cilium agent recreates `hubble.sock` when it restarts, so from then on every dial fails until the container is restarted
/// and remounts the new socket. The reader therefore exits non-zero and lets the kubelet do that.
#[derive(Debug)]
pub struct Unreachable {
    pub after: Duration,
    pub last: String,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no successful dial of the Hubble socket for {:?} (last error: {}); exiting so the kubelet restarts the container and remounts the socket", self.after, self.last)
    }
}
impl std::error::Error for Unreachable {}

/// Dials the Observer service on the Unix socket at `path`.
pub async fn connect(path: &Path) -> Result<ObserverClient<Channel>, tonic::transport::Error> {
    let path: PathBuf = path.to_path_buf();
    // The URI is required by the API and ignored by the connector.
    let channel = Endpoint::try_from("http://hubble.invalid")?
        .connect_timeout(DIAL_TIMEOUT)
        // A half-dead agent connection (the stream is idle for long stretches) is detected by keepalive pings.
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = path.clone();
            async move {
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(
                    tokio::net::UnixStream::connect(path).await?,
                ))
            }
        }))
        .await?;
    // A flow is small, but a lost-events or node-status frame must never hit the default 4 MiB cap and kill the stream.
    Ok(ObserverClient::new(channel).max_decoding_message_size(16 * 1024 * 1024))
}

/// The server-side filter: dropped egress flows whose source pod is in `namespace` (`<namespace>/` is Hubble's prefix form). The
/// reader still checks every field itself ([`crate::select`]); this only keeps the stream small.
pub fn drop_filter(namespace: &str) -> FlowFilter {
    FlowFilter {
        source_pod: vec![format!("{namespace}/")],
        verdict: vec![Verdict::Dropped as i32],
        traffic_direction: vec![TrafficDirection::Egress as i32],
        ..Default::default()
    }
}

/// The request: follow new flows only (no history replay: a restarted reader must not re-post what it already did).
pub fn follow_request(namespace: &str) -> GetFlowsRequest {
    GetFlowsRequest {
        follow: true,
        whitelist: vec![drop_filter(namespace)],
        ..Default::default()
    }
}

/// The delay before retry number `attempt` (0 is the first): doubling from [`INITIAL_BACKOFF`] to [`MAX_BACKOFF`], then jittered
/// to between half and all of it so many nodes do not redial an agent in step.
pub fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = INITIAL_BACKOFF
        .saturating_mul(1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX))
        .min(MAX_BACKOFF);
    base.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

/// Why one connection ended.
#[derive(Debug)]
pub enum Ended {
    /// The dial failed (no socket, permission, agent not listening).
    Dial(String),
    /// The stream could not be opened or broke.
    Stream(String),
    /// The server closed the stream cleanly.
    Closed,
}

/// Keeps one `GetFlows` stream open: dial, read until it ends, back off, repeat. Every flow goes to `on_flow`. The `connected`
/// gauge is 1 while a stream is open. Runs until `stop` resolves, or returns [`Unreachable`] after `exit_after` of failed dials.
pub async fn run(
    socket: PathBuf,
    namespace: String,
    metrics: &Metrics,
    on_flow: impl Fn(Flow),
    exit_after: Duration,
    stop: impl Future<Output = ()>,
) -> Result<(), Unreachable> {
    let once = || stream_once(&socket, &namespace, metrics, &on_flow);
    reconnect_loop(once, &socket, metrics, exit_after, stop).await
}

/// The retry policy around one connection attempt `once`: after it ends, wait [`backoff`] (restarting from the first step when the
/// connection had stayed up for [`HEALTHY_AFTER`]) and try again, until `stop` resolves. If dialling fails for `exit_after` without a
/// single success (any attempt that got past the dial resets the clock) it returns [`Unreachable`].
pub async fn reconnect_loop<Fut: Future<Output = Ended>>(
    once: impl Fn() -> Fut,
    socket: &Path,
    metrics: &Metrics,
    exit_after: Duration,
    stop: impl Future<Output = ()>,
) -> Result<(), Unreachable> {
    tokio::pin!(stop);
    let mut attempt: u32 = 0;
    let mut last_dial_ok = Instant::now();
    loop {
        let started = Instant::now();
        let ended = tokio::select! {
            () = &mut stop => {
                metrics.connected(false);
                return Ok(());
            }
            e = once() => e,
        };
        metrics.connected(false);
        match &ended {
            Ended::Dial(why) => {
                if last_dial_ok.elapsed() >= exit_after {
                    return Err(Unreachable {
                        after: exit_after,
                        last: why.clone(),
                    });
                }
            }
            _ => last_dial_ok = Instant::now(),
        }
        if started.elapsed() >= HEALTHY_AFTER {
            attempt = 0;
        }
        let wait = backoff(attempt, rand::random::<f64>());
        attempt = attempt.saturating_add(1);
        eprintln!(
            "kubeclaw-flow-reader: hubble {} ended ({ended:?}); redialling in {wait:?}",
            socket.display()
        );
        tokio::select! { () = &mut stop => return Ok(()), () = tokio::time::sleep(wait) => {} }
    }
}

async fn stream_once(
    socket: &Path,
    namespace: &str,
    metrics: &Metrics,
    on_flow: &impl Fn(Flow),
) -> Ended {
    let mut client = match connect(socket).await {
        Ok(c) => c,
        Err(e) => return Ended::Dial(e.to_string()),
    };
    // Connected means the dial succeeded: Hubble sends no response headers until its first flow, so `get_flows` may stay pending
    // for as long as the node is quiet, and the gauge must not wait for it.
    metrics.connected(true);
    let mut stream = match client.get_flows(follow_request(namespace)).await {
        Ok(r) => r.into_inner(),
        Err(e) => return Ended::Stream(e.to_string()),
    };
    loop {
        match stream.message().await {
            Ok(Some(resp)) => {
                use proto::observer::get_flows_response::ResponseTypes;
                match resp.response_types {
                    Some(ResponseTypes::Flow(f)) => on_flow(f),
                    Some(ResponseTypes::LostEvents(l)) => metrics.lost(l.num_events_lost),
                    _ => {}
                }
            }
            Ok(None) => return Ended::Closed,
            Err(e) => return Ended::Stream(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Metrics;
    use std::sync::{Arc, Mutex};

    #[test]
    fn backoff_doubles_to_the_cap_with_bounded_jitter() {
        let full: Vec<u64> = (0..9).map(|a| backoff(a, 1.0).as_millis() as u64).collect();
        assert_eq!(
            full,
            [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]
        );
        assert_eq!(backoff(0, 0.0), Duration::from_millis(250));
        assert_eq!(
            backoff(40, 1.0),
            MAX_BACKOFF,
            "a huge attempt count must not overflow"
        );
        assert_eq!(backoff(3, 7.0), backoff(3, 1.0), "jitter is clamped");
    }

    #[test]
    fn the_request_follows_and_filters_to_dropped_egress_of_the_namespace() {
        let r = follow_request("kubeclaw");
        assert!(r.follow);
        assert_eq!(r.number, 0, "no history replay");
        let f = &r.whitelist[0];
        assert_eq!(f.source_pod, ["kubeclaw/"]);
        assert_eq!(f.verdict, [Verdict::Dropped as i32]);
        assert_eq!(f.traffic_direction, [TrafficDirection::Egress as i32]);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnects_with_backoff_when_the_socket_is_missing() {
        // The real dial against a path that does not exist, under a paused clock: the loop must keep redialling, spaced by the
        // doubling jittered backoff, and report connected 0 throughout.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("missing.sock");
        let metrics = Metrics::new();
        let times = Mutex::new(Vec::<Instant>::new());
        let once = || async {
            times.lock().unwrap().push(Instant::now());
            match connect(&socket).await {
                Ok(_) => Ended::Closed,
                Err(e) => Ended::Dial(e.to_string()),
            }
        };
        let t0 = Instant::now();
        reconnect_loop(
            once,
            &socket,
            &metrics,
            Duration::from_secs(100_000),
            tokio::time::sleep(Duration::from_secs(300)),
        )
        .await
        .unwrap();
        let times = times.into_inner().unwrap();
        // The jitter is random, so the count is bounded by the schedule itself: every wait at its longest (jitter 1) gives the
        // fewest dials, every wait at its shortest (jitter 0) the most. Both include the immediate first dial.
        let dials_within = |jitter: f64| {
            let (mut at, mut n) = (Duration::ZERO, 1usize);
            loop {
                at += backoff(n as u32 - 1, jitter);
                if at >= Duration::from_secs(300) {
                    return n;
                }
                n += 1;
            }
        };
        let (fewest, most) = (dials_within(1.0), dials_within(0.0));
        assert_eq!((fewest, most), (15, 25), "the schedule's bounds");
        assert!(
            times.len() >= fewest,
            "it keeps redialling: {} dials",
            times.len()
        );
        assert!(
            times.len() <= most,
            "no tight loop: {} dials in 300 s",
            times.len()
        );
        assert_eq!(times[0], t0, "the first dial is immediate");
        for (i, w) in times.windows(2).enumerate() {
            let gap = w[1] - w[0];
            let max = backoff(i as u32, 1.0);
            assert!(
                gap >= max / 2 && gap <= max,
                "gap {i} = {gap:?} not within [{:?}, {max:?}]",
                max / 2
            );
        }
        assert_eq!(metrics.connected_value(), 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_stayed_up_restarts_the_backoff() {
        let metrics = Metrics::new();
        let dials = Mutex::new(Vec::<Instant>::new());
        let once = || async {
            let n = {
                let mut d = dials.lock().unwrap();
                d.push(Instant::now());
                d.len()
            };
            if n == 4 {
                tokio::time::sleep(HEALTHY_AFTER + Duration::from_secs(1)).await;
            }
            Ended::Closed
        };
        reconnect_loop(
            once,
            Path::new("s"),
            &metrics,
            Duration::from_secs(100_000),
            tokio::time::sleep(Duration::from_secs(120)),
        )
        .await
        .unwrap();
        let d = dials.into_inner().unwrap();
        let gap_after_healthy = d[4] - d[3] - (HEALTHY_AFTER + Duration::from_secs(1));
        assert!(
            gap_after_healthy <= INITIAL_BACKOFF,
            "the healthy stream's end waits the first step: {gap_after_healthy:?}"
        );
        // The failures before it had grown past it.
        assert!(d[3] - d[2] > INITIAL_BACKOFF);
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_dial_failure_exits_and_a_success_resets_the_clock() {
        let metrics = Metrics::new();
        // Always failing: returns an error after the limit, not before, and does not redial tightly.
        let t0 = Instant::now();
        let n = Mutex::new(0u32);
        let fail = || async {
            *n.lock().unwrap() += 1;
            Ended::Dial("no such file".into())
        };
        let err = reconnect_loop(
            fail,
            Path::new("s"),
            &metrics,
            Duration::from_secs(60),
            std::future::pending(),
        )
        .await
        .expect_err("must give up");
        let waited = Instant::now() - t0;
        assert!(
            waited >= Duration::from_secs(60) && waited < Duration::from_secs(95),
            "{waited:?}"
        );
        assert!(err.to_string().contains("no such file") && err.to_string().contains("remounts"));
        assert!(*n.lock().unwrap() < 20);
        // A dial that works (the stream then ends, closed or with a stream error) restarts the clock: the loop gives up only
        // 60 s after that success.
        for success in [Ended::Closed, Ended::Stream("reset by peer".into())] {
            let calls = Mutex::new(Vec::<Instant>::new());
            let once = || async {
                let k = {
                    let mut c = calls.lock().unwrap();
                    c.push(Instant::now());
                    c.len()
                };
                if k == 6 {
                    match &success {
                        Ended::Closed => Ended::Closed,
                        other => Ended::Stream(format!("{other:?}")),
                    }
                } else {
                    Ended::Dial("refused".into())
                }
            };
            let start = Instant::now();
            let r = reconnect_loop(
                once,
                Path::new("s"),
                &metrics,
                Duration::from_secs(60),
                std::future::pending(),
            )
            .await;
            assert!(r.is_err());
            let calls = calls.into_inner().unwrap();
            let ok_at = calls[5] - start;
            let end = Instant::now() - start;
            assert!(
                end - ok_at >= Duration::from_secs(60),
                "{success:?}: clock restarted at the success: ok {ok_at:?} end {end:?}"
            );
        }
    }

    // ---- a fake Hubble on a temp Unix socket ----

    use super::proto::flow::{LostEvent, Verdict as V};
    use super::proto::observer::{
        get_flows_response::ResponseTypes,
        observer_server::{Observer, ObserverServer},
        GetAgentEventsRequest, GetAgentEventsResponse, GetDebugEventsRequest,
        GetDebugEventsResponse, GetFlowsResponse, GetNamespacesRequest, GetNamespacesResponse,
        GetNodesRequest, GetNodesResponse, ServerStatusRequest, ServerStatusResponse,
    };
    use std::collections::VecDeque;
    use std::pin::Pin;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
    use tonic::{Request, Response, Status};

    type Item = Result<GetFlowsResponse, Status>;
    type Boxed<T> = Pin<Box<dyn tokio_stream::Stream<Item = Result<T, Status>> + Send>>;

    /// Each `GetFlows` call takes the next prepared stream, and the request is recorded.
    struct FakeHubble {
        streams: Mutex<VecDeque<mpsc::Receiver<Item>>>,
        requests: Arc<Mutex<Vec<GetFlowsRequest>>>,
        /// The first `GetFlows` waits for this before answering, like Hubble on a quiet node: no response headers go out.
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[tonic::async_trait]
    impl Observer for FakeHubble {
        type GetFlowsStream = ReceiverStream<Item>;
        type GetAgentEventsStream = Boxed<GetAgentEventsResponse>;
        type GetDebugEventsStream = Boxed<GetDebugEventsResponse>;

        async fn get_flows(
            &self,
            req: Request<GetFlowsRequest>,
        ) -> Result<Response<Self::GetFlowsStream>, Status> {
            self.requests.lock().unwrap().push(req.into_inner());
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            let rx = self
                .streams
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Status::unavailable("no more streams"))?;
            Ok(Response::new(ReceiverStream::new(rx)))
        }
        async fn get_agent_events(
            &self,
            _: Request<GetAgentEventsRequest>,
        ) -> Result<Response<Self::GetAgentEventsStream>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn get_debug_events(
            &self,
            _: Request<GetDebugEventsRequest>,
        ) -> Result<Response<Self::GetDebugEventsStream>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn get_nodes(
            &self,
            _: Request<GetNodesRequest>,
        ) -> Result<Response<GetNodesResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn get_namespaces(
            &self,
            _: Request<GetNamespacesRequest>,
        ) -> Result<Response<GetNamespacesResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn server_status(
            &self,
            _: Request<ServerStatusRequest>,
        ) -> Result<Response<ServerStatusResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
    }

    async fn until(what: &str, mut cond: impl FnMut() -> bool) {
        for _ in 0..500 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn streams_against_a_fake_hubble_and_tracks_connected_flows_lost_events_and_eof() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hubble.sock");
        let (tx1, rx1) = mpsc::channel::<Item>(8);
        let (tx2, rx2) = mpsc::channel::<Item>(8);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let fake = FakeHubble {
            streams: Mutex::new([rx1, rx2].into()),
            requests: requests.clone(),
            gate: Mutex::new(Some(gate_rx)),
        };
        let listener = UnixListenerStream::new(tokio::net::UnixListener::bind(&socket).unwrap());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(ObserverServer::new(fake))
                .serve_with_incoming(listener),
        );

        let metrics = Metrics::new();
        let flows = Mutex::new(Vec::<Flow>::new());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let reader = run(
            socket.clone(),
            "kubeclaw".into(),
            &metrics,
            |f| flows.lock().unwrap().push(f),
            Duration::from_secs(100_000),
            async {
                let _ = stop_rx.await;
            },
        );
        let driver = async {
            // The agent accepted the request but answers nothing, not even headers (a quiet node): `get_flows` is still pending
            // in the reader, and the gauge is already 1.
            until("the request", || !requests.lock().unwrap().is_empty()).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(requests.lock().unwrap().len(), 1);
            assert_eq!(
                metrics.connected_value(),
                1.0,
                "connected while get_flows is still pending"
            );
            assert!(flows.lock().unwrap().is_empty());
            assert_eq!(requests.lock().unwrap()[0], follow_request("kubeclaw"));
            gate_tx.send(()).unwrap();
            // A flow is delivered.
            let flow = Flow {
                verdict: V::Dropped as i32,
                ..Default::default()
            };
            tx1.send(Ok(GetFlowsResponse {
                response_types: Some(ResponseTypes::Flow(flow)),
                ..Default::default()
            }))
            .await
            .unwrap();
            until("the flow", || flows.lock().unwrap().len() == 1).await;
            assert_eq!(flows.lock().unwrap()[0].verdict(), V::Dropped);
            // Lost events count as drops, and the stream carries on.
            let lost = LostEvent {
                num_events_lost: 7,
                ..Default::default()
            };
            tx1.send(Ok(GetFlowsResponse {
                response_types: Some(ResponseTypes::LostEvents(lost)),
                ..Default::default()
            }))
            .await
            .unwrap();
            until("lost events", || metrics.dropped_value("lost") == 7).await;
            assert_eq!(metrics.connected_value(), 1.0);
            // EOF: the gauge drops to 0 and the reader redials the next stream.
            drop(tx1);
            until("redial after EOF", || requests.lock().unwrap().len() == 2).await;
            until("connected again", || metrics.connected_value() == 1.0).await;
            tx2.send(Ok(GetFlowsResponse {
                response_types: Some(ResponseTypes::Flow(Flow::default())),
                ..Default::default()
            }))
            .await
            .unwrap();
            until("the second stream's flow", || {
                flows.lock().unwrap().len() == 2
            })
            .await;
            drop(tx2);
            let _ = stop_tx.send(());
        };
        let (stopped, ()) = tokio::join!(reader, driver);
        stopped.expect("stopped by `stop`, not by giving up");
        assert_eq!(
            metrics.connected_value(),
            0.0,
            "the gauge is 0 once the reader stopped on a closed stream"
        );
        // dial, EOF, redial, stop: a history, so a stalled host cannot miss the 0 between streams.
        let mut seq = metrics.history.lock().unwrap().clone();
        seq.dedup();
        assert_eq!(seq, [true, false, true, false]);
    }
}

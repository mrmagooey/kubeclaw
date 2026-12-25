//! A stub Anthropic server for real-binary tests: plain axum on `127.0.0.1:0`, answering `POST /anthropic/v1/messages` only.
//! The FIRST request streams `message_start` and then holds the stream open until [`LlmStub::release_first`]; every later request is
//! answered at once with a complete reply plus usage. Point `KUBECLAW_BROKER_ANTHROPIC_BASE_URL` at [`LlmStub::base_url`].
#![allow(dead_code)]

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use tokio::sync::{mpsc, Notify, Semaphore};

struct Inner {
    calls: AtomicUsize,
    release: Notify,
    /// Requests being served now (arrived, stream not finished or dropped) and the highest that was ever seen.
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    /// Gated mode: EVERY request holds its stream until a permit is added with [`LlmStub::release`].
    gate: Option<Semaphore>,
    /// Gated mode only: a request whose body contains this text is answered at once and counted in `marked`, not gated.
    pass_marker: Option<String>,
    marked: AtomicUsize,
    /// The first request is answered at once with a `tool_use` of this tool and these arguments; every later one with plain text.
    tool_use: Option<(String, serde_json::Value)>,
    /// How many model requests (the first ones, marked gateway calls aside) answer with `tool_use`; 1 unless a constructor says more.
    tool_use_requests: usize,
}

pub struct LlmStub {
    pub addr: std::net::SocketAddr,
    inner: Arc<Inner>,
    task: tokio::task::JoinHandle<()>,
}

fn event(name: &str, data: serde_json::Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn start_event() -> String {
    event(
        "message_start",
        serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 11}}}),
    )
}

fn rest_events() -> String {
    [
        event(
            "content_block_start",
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        event(
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "stub reply"}}),
        ),
        event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        event(
            "message_delta",
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        ),
        event("message_stop", serde_json::json!({"type": "message_stop"})),
    ]
    .concat()
}

fn tool_use_events(name: &str, input: &serde_json::Value) -> String {
    [
        start_event(),
        event(
            "content_block_start",
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": name}}),
        ),
        event(
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
        ),
        event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        event(
            "message_delta",
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
        ),
        event("message_stop", serde_json::json!({"type": "message_stop"})),
    ]
    .concat()
}

async fn messages(State(inner): State<Arc<Inner>>, body: axum::body::Bytes) -> Response {
    if let Some(marker) = &inner.pass_marker {
        if String::from_utf8_lossy(&body).contains(marker.as_str()) {
            inner.marked.fetch_add(1, Ordering::SeqCst);
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(format!("{}{}", start_event(), rest_events())))
                .unwrap();
        }
    }
    let n = inner.calls.fetch_add(1, Ordering::SeqCst) + 1;
    if let (true, Some((name, input))) = (n <= inner.tool_use_requests, &inner.tool_use) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(tool_use_events(name, input)))
            .unwrap();
    }
    let now = inner.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    inner.max_in_flight.fetch_max(now, Ordering::SeqCst);
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream");
    if n > 1 && inner.gate.is_none() {
        let all = format!("{}{}", start_event(), rest_events());
        inner.in_flight.fetch_sub(1, Ordering::SeqCst);
        return builder.body(Body::from(all)).unwrap();
    }
    let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(4);
    tokio::spawn(async move {
        let _ = tx.send(Ok(start_event())).await;
        // Held until released, or until the client goes away (a cancelled or killed caller no longer counts as in flight).
        let released = async {
            match &inner.gate {
                Some(g) => g.acquire().await.unwrap().forget(),
                None => inner.release.notified().await,
            }
        };
        tokio::select! {
            _ = released => { let _ = tx.send(Ok(rest_events())).await; }
            _ = tx.closed() => {}
        }
        inner.in_flight.fetch_sub(1, Ordering::SeqCst);
    });
    builder
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap()
}

impl LlmStub {
    pub async fn start() -> LlmStub {
        Self::start_with(false, None, None, 1).await
    }

    /// A stub whose first request answers with a call of `tool` (the model-facing name, `capability__tool`) with `input`; every later
    /// request answers with plain text at once.
    pub async fn calling(tool: &str, input: serde_json::Value) -> LlmStub {
        Self::start_with(false, None, Some((tool.to_string(), input)), 1).await
    }

    /// [`LlmStub::gated_except`] whose first `requests` model requests (a turn's first model call and its re-execution's) answer at
    /// once with a call of `tool` (the model-facing name) with `input`: the turn they belong to is then held INSIDE that call, as a
    /// call of the capability that parks, with its delegation in flight, instead of held in the model.
    pub async fn gated_except_calling(
        marker: &str,
        tool: &str,
        input: serde_json::Value,
        requests: usize,
    ) -> LlmStub {
        Self::start_with(
            true,
            Some(marker.to_string()),
            Some((tool.to_string(), input)),
            requests,
        )
        .await
    }

    /// A gated stub that answers at once, and counts apart (`marked_calls`, not `calls`), a request whose body contains `marker`: a
    /// gateway call of a test, while every model call of a turn is held until [`LlmStub::release`].
    pub async fn gated_except(marker: &str) -> LlmStub {
        Self::start_with(true, Some(marker.to_string()), None, 1).await
    }

    /// A stub in gated mode: every request holds its stream until [`LlmStub::release`] gives it a permit (permits go to waiting
    /// requests in arrival order).
    pub async fn gated() -> LlmStub {
        Self::start_with(true, None, None, 1).await
    }

    async fn start_with(
        gated: bool,
        pass_marker: Option<String>,
        tool_use: Option<(String, serde_json::Value)>,
        tool_use_requests: usize,
    ) -> LlmStub {
        let inner = Arc::new(Inner {
            calls: AtomicUsize::new(0),
            release: Notify::new(),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            gate: gated.then(|| Semaphore::new(0)),
            pass_marker,
            marked: AtomicUsize::new(0),
            tool_use,
            tool_use_requests,
        });
        let app = Router::new()
            .route("/anthropic/v1/messages", post(messages))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        LlmStub { addr, inner, task }
    }

    /// The value for `KUBECLAW_BROKER_ANTHROPIC_BASE_URL`.
    pub fn base_url(&self) -> String {
        format!("http://{}/anthropic", self.addr)
    }

    /// How many `/anthropic/v1/messages` requests have arrived.
    pub fn calls(&self) -> usize {
        self.inner.calls.load(Ordering::SeqCst)
    }

    /// The requests that carried the `gated_except` marker.
    pub fn marked_calls(&self) -> usize {
        self.inner.marked.load(Ordering::SeqCst)
    }

    /// Lets the held first request finish its stream (a permit is stored when nobody waits yet).
    pub fn release_first(&self) {
        self.inner.release.notify_one();
    }

    /// Gated mode: lets `n` more requests finish.
    pub fn release(&self, n: usize) {
        self.inner
            .gate
            .as_ref()
            .expect("a gated stub")
            .add_permits(n);
    }

    /// Requests being served right now.
    pub fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::SeqCst)
    }

    /// The highest number of requests served at once since the stub started.
    pub fn max_in_flight(&self) -> usize {
        self.inner.max_in_flight.load(Ordering::SeqCst)
    }

    /// Polls until at least `n` requests arrived; panics after 60 s.
    pub async fn wait_calls(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.calls() < n {
            assert!(
                Instant::now() < deadline,
                "stub saw {} calls, wanted {n}",
                self.calls()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for LlmStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

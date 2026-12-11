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
use tokio::sync::{mpsc, Notify};

struct Inner {
    calls: AtomicUsize,
    release: Notify,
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

async fn messages(State(inner): State<Arc<Inner>>) -> Response {
    let n = inner.calls.fetch_add(1, Ordering::SeqCst) + 1;
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream");
    if n > 1 {
        let all = format!("{}{}", start_event(), rest_events());
        return builder.body(Body::from(all)).unwrap();
    }
    let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(4);
    tokio::spawn(async move {
        let _ = tx.send(Ok(start_event())).await;
        inner.release.notified().await;
        let _ = tx.send(Ok(rest_events())).await;
    });
    builder
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap()
}

impl LlmStub {
    pub async fn start() -> LlmStub {
        let inner = Arc::new(Inner {
            calls: AtomicUsize::new(0),
            release: Notify::new(),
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

    /// Lets the held first request finish its stream (a permit is stored when nobody waits yet).
    pub fn release_first(&self) {
        self.inner.release.notify_one();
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

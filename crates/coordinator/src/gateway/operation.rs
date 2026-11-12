//! The gateway's operation shape (docs/specs/2026-10-05-v2-gateway-embeddings.md §4, extended by
//! docs/specs/2026-10-05-v2-gateway-chat.md §4 with streaming).
//! Everything that is the same for every gateway operation lives here ONCE: the
//! in-flight permit, the capped body read, authentication, `admit` (steps 4-9), the
//! generic upstream forward, the response pass-through, the buffered cap, the SSE tee and
//! the completion log. An operation supplies only what differs (`Operation`).
use super::error::{ErrorShape, Reason};
use super::wire::read_capped_body;
use super::{admit, authenticate, GatewayConfig, GatewayState, Target};
use crate::llm::upstream::{UpstreamError, UpstreamRoute};
use crate::quota::QuotaKind;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use futures::StreamExt;
use kubeclaw_broker::DelegationMode;
use std::sync::Arc;

/// Longest upstream request id the gateway will echo or log (real ones are ~30 bytes).
pub(crate) const MAX_REQUEST_ID_BYTES: usize = 128;

/// The upstream request id, dropped when it is longer than the bound.
fn bounded_request_id(v: Option<&HeaderValue>) -> Option<&HeaderValue> {
    v.filter(|v| v.len() <= MAX_REQUEST_ID_BYTES)
}

/// One request's log context; the operation's `log_completed` writes its own line.
pub(crate) struct RequestLog {
    pub sub: String,
    pub via: String,
    pub mode: &'static str,
    pub model: String,
    pub status: u16,
    /// The upstream's request-id response header, when it sent one (bounded).
    pub request_id: Option<String>,
}

/// What one gateway operation supplies (spec §4). Zero-sized marker types implement it.
pub(crate) trait Operation: Send + Sync + 'static {
    /// What validation extracts that later steps need (the log line's model, the stream flag).
    type Parsed: Send + 'static;
    /// Operation-specific usage, read from the response for the log line only.
    type Usage: Default + Copy + Send + 'static;

    /// Names the operation in the gateway's own diagnostics (the upstream-failure warning).
    const NAME: &'static str;
    /// How this operation's refusals are rendered.
    const ERROR_SHAPE: ErrorShape;
    /// Which upstream response header is echoed to the caller and logged.
    const REQUEST_ID_HEADER: HeaderName;
    /// The refusal for a buffered upstream response over the operation's cap.
    const OVERSIZE: Reason;

    /// Resource + declared check (steps 6-7).
    fn target() -> Target;
    /// Step 9.
    fn quota_kind() -> QuotaKind;
    /// The upstream, or a refusal answered before any other step.
    fn route(state: &GatewayState) -> Result<UpstreamRoute, Reason>;
    fn max_response_bytes(state: &GatewayState) -> usize;
    /// Step 3a: in memory, before any database work.
    fn validate(config: &GatewayConfig, body: &[u8]) -> Result<Self::Parsed, Reason>;
    fn model(parsed: &Self::Parsed) -> &str;
    fn wants_stream(parsed: &Self::Parsed) -> bool;
    /// The ONLY caller-derived headers that travel upstream (beyond the coordinator's
    /// token and content-type). `UpstreamClient::forward` refuses credential names.
    fn forward_headers(caller: &HeaderMap) -> Vec<(HeaderName, HeaderValue)>;
    /// Usage out of a buffered 2xx body (log line only; absent => omitted).
    fn usage_from_body(body: &[u8]) -> Self::Usage;
    /// Usage out of one SSE event block (log line only).
    fn scan_sse_block(block: &str, usage: &mut Self::Usage);
    /// The operation's own tracing target/line.
    fn log_completed(log: &RequestLog, usage: Self::Usage);
}

pub(crate) async fn handler<Op: Operation>(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run::<Op>(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.render(Op::ERROR_SHAPE),
    }
}

async fn run<Op: Operation>(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    // Step 0: an unconfigured operation answers before anything else (spec R8).
    let route = Op::route(state)?;
    // Step 1: concurrency permit, then the body cap -- both BEFORE authentication.
    let permit = state.permits.clone().try_acquire_owned().map_err(|_| {
        tracing::warn!(
            reason = Reason::ConcurrencyCap.code(),
            "gateway request refused"
        );
        Reason::ConcurrencyCap
    })?;
    let bytes = read_capped_body(state, &headers, body).await?;
    // Steps 2-3.
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway request refused before a verified principal"
        );
    })?;
    // Step 3a: cheap, in-memory, before any DB work.
    let parsed = Op::validate(&state.config, &bytes)?;
    // Steps 4-9.
    let admitted = admit(state, claims, Op::target(), Some(Op::quota_kind()), false).await?;
    perform::<Op>(state, &route, admitted, parsed, bytes, headers, permit).await
}

/// Owns what must live exactly as long as a streamed response: the concurrency permit
/// and the log context. Dropped on normal end AND on client disconnect -- so the permit
/// is released and the line still logs.
struct StreamGuard<Op: Operation> {
    log: RequestLog,
    usage: Op::Usage,
    buf: String,
    scanning: bool,
    /// Bytes at the front of `buf` already searched for an event terminator (the incomplete
    /// tail), so a slow stream of small reads never rescans it (no O(n^2)).
    searched: usize,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl<Op: Operation> StreamGuard<Op> {
    fn new(log: RequestLog, permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        StreamGuard {
            log,
            usage: Op::Usage::default(),
            buf: String::new(),
            scanning: true,
            searched: 0,
            _permit: permit,
        }
    }

    fn scan(&mut self, chunk: &[u8]) {
        if !self.scanning {
            return;
        }
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        // Drain every COMPLETE event first: one read may carry far more than the bound in
        // finished events, and only the unfinished tail is what the bound is about.
        let (mut start, mut from) = (0, self.searched);
        while let Some(rel) = self.buf.as_bytes()[from..]
            .windows(2)
            .position(|w| w == b"\n\n")
        {
            let end = from + rel + 2;
            Op::scan_sse_block(&self.buf[start..end], &mut self.usage);
            (start, from) = (end, end);
        }
        self.buf.drain(..start);
        // Resume next time one byte before the end: the terminator may straddle two reads.
        self.searched = self.buf.len().saturating_sub(1);
        // Bounded like the coordinator's own SSE reader: never abort the
        // caller's stream over a scan problem, just stop scanning.
        if self.buf.len() > crate::llm::anthropic::MAX_SSE_BUFFER_BYTES {
            self.scanning = false;
            self.buf.clear();
        }
    }
}

impl<Op: Operation> Drop for StreamGuard<Op> {
    fn drop(&mut self) {
        Op::log_completed(&self.log, self.usage);
    }
}

/// A refused request or failed mint is a gateway bug (500, `error` log); a network or
/// broker failure is the upstream's (502, `warn` log).
fn upstream_failure<Op: Operation>(e: UpstreamError) -> Reason {
    match e {
        UpstreamError::Refused(e) => {
            tracing::error!(error = ?e, operation = Op::NAME, "gateway refused to build the upstream request");
            Reason::Internal
        }
        UpstreamError::Transport(e) => {
            tracing::warn!(error = ?e, operation = Op::NAME, "gateway upstream call failed");
            Reason::UpstreamTransport
        }
    }
}

async fn perform<Op: Operation>(
    state: &Arc<GatewayState>,
    route: &UpstreamRoute,
    admitted: super::Admitted,
    parsed: Op::Parsed,
    body: bytes::Bytes,
    headers: HeaderMap,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Reason> {
    // The ONLY caller-derived headers that travel upstream.
    let extra = Op::forward_headers(&headers);
    let upstream = state
        .upstream
        .forward(route, body, &extra)
        .await
        .map_err(upstream_failure::<Op>)?;
    let status = upstream.status();
    let mut builder = Response::builder().status(status);
    // Pass through exactly content-type, retry-after and the operation's request-id; nothing else.
    if let Some(ct) = upstream.headers().get(CONTENT_TYPE) {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    if let Some(ra) = upstream.headers().get(RETRY_AFTER) {
        builder = builder.header(RETRY_AFTER, ra);
    }
    // Plus the upstream's request id, so a caller can quote it in a support request.
    let request_id = bounded_request_id(upstream.headers().get(Op::REQUEST_ID_HEADER));
    if let Some(id) = request_id {
        builder = builder.header(Op::REQUEST_ID_HEADER, id);
    }
    let mut log = RequestLog {
        sub: admitted.claims.sub.clone(),
        via: admitted.via.clone(),
        mode: match admitted.claims.mode {
            DelegationMode::Turn => "turn",
            DelegationMode::Service => "service",
            DelegationMode::Task => "task",
        },
        model: Op::model(&parsed).to_string(),
        status: status.as_u16(),
        request_id: request_id.and_then(|v| v.to_str().ok()).map(str::to_string),
    };

    if status.is_success() && Op::wants_stream(&parsed) {
        let mut guard = StreamGuard::<Op>::new(log, permit);
        let tee = async_stream::stream! {
            let mut upstream = Box::pin(upstream.bytes_stream());
            while let Some(chunk) = upstream.next().await {
                match chunk {
                    Ok(bytes) => {
                        guard.scan(&bytes);
                        yield Ok::<bytes::Bytes, std::io::Error>(bytes);
                    }
                    Err(e) => {
                        yield Err(std::io::Error::other(e));
                        break;
                    }
                }
            }
        };
        return builder
            .body(Body::from_stream(tee))
            .map_err(|_| Reason::Internal);
    }

    // Buffered (non-streaming, or any non-2xx): up to the operation's cap, larger -> its oversize refusal.
    let cap = Op::max_response_bytes(state);
    let mut collected: Vec<u8> = Vec::new();
    let mut stream = Box::pin(upstream.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Reason::UpstreamTransport)?;
        if collected.len() + chunk.len() > cap {
            // The caller gets the oversize refusal (502), so that is the line's status; the
            // request id still correlates with the upstream's logs; no usage is read.
            log.status = 502;
            Op::log_completed(&log, Op::Usage::default());
            return Err(Op::OVERSIZE);
        }
        collected.extend_from_slice(&chunk);
    }
    let usage = if status.is_success() {
        Op::usage_from_body(&collected)
    } else {
        Op::Usage::default()
    };
    Op::log_completed(&log, usage);
    drop(permit);
    builder
        .body(Body::from(collected))
        .map_err(|_| Reason::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_upstream_request_is_internal_and_a_transport_failure_is_502() {
        use super::super::messages::Messages;
        assert_eq!(
            upstream_failure::<Messages>(UpstreamError::Refused(anyhow::anyhow!("x"))),
            Reason::Internal
        );
        assert_eq!(
            upstream_failure::<Messages>(UpstreamError::Transport(anyhow::anyhow!("x"))),
            Reason::UpstreamTransport
        );
    }

    #[test]
    fn request_id_is_dropped_when_over_128_bytes() {
        let ok = HeaderValue::from_str(&"a".repeat(128)).unwrap();
        let long = HeaderValue::from_str(&"a".repeat(129)).unwrap();
        assert_eq!(bounded_request_id(Some(&ok)), Some(&ok), "128 is kept");
        assert_eq!(bounded_request_id(Some(&long)), None, "129 is dropped");
        assert_eq!(bounded_request_id(None), None);
    }

    fn test_guard<Op: Operation>() -> StreamGuard<Op> {
        StreamGuard::new(
            RequestLog {
                sub: "s".into(),
                via: "v".into(),
                mode: "service",
                model: "m".into(),
                status: 200,
                request_id: None,
            },
            std::sync::Arc::new(tokio::sync::Semaphore::new(1))
                .try_acquire_owned()
                .unwrap(),
        )
    }

    const USAGE_EVENT: &str = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7}}\n\n";

    /// Complete events are drained BEFORE the bound applies to the unfinished tail (G4b final
    /// review): ONE read carrying more than `MAX_SSE_BUFFER_BYTES` of finished events still
    /// reaches the usage chunk. Mutation: apply the bound before draining.
    #[test]
    fn one_read_of_many_complete_events_still_yields_the_usage_chunk() {
        use super::super::chat::Chat;
        let filler = "data: {\"choices\":[{\"delta\":{\"content\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}}],\"usage\":null}\n\n";
        let n = crate::llm::anthropic::MAX_SSE_BUFFER_BYTES / filler.len() + 10;
        let read = format!("{}{USAGE_EVENT}data: [DONE]\n\n", filler.repeat(n));
        assert!(read.len() > crate::llm::anthropic::MAX_SSE_BUFFER_BYTES);
        let mut g = test_guard::<Chat>();
        g.scan(read.as_bytes());
        assert_eq!(g.usage.total_tokens, Some(7));
        assert!(g.scanning, "the bound was never hit: the tail is empty");
    }

    /// A never-terminated event still stops scanning at the bound (the usage after it is not
    /// read), and an event split across reads is reassembled (control).
    #[test]
    fn an_unterminated_event_stops_scanning_at_the_bound_and_split_events_reassemble() {
        use super::super::chat::Chat;
        let mut g = test_guard::<Chat>();
        let junk = "x".repeat(crate::llm::anthropic::MAX_SSE_BUFFER_BYTES + 1);
        g.scan(format!("data: {junk}").as_bytes());
        assert!(!g.scanning);
        g.scan(USAGE_EVENT.as_bytes());
        assert_eq!(g.usage.total_tokens, None, "scanning stopped for good");
        // control: the terminator straddling two reads, and a multi-byte char split nowhere
        // near it, still frames the event
        let mut g = test_guard::<Chat>();
        let (a, b) = USAGE_EVENT.split_at(USAGE_EVENT.len() - 1);
        g.scan("data: {\"x\":\"\u{e9}\"}\n".as_bytes());
        g.scan(b"\n");
        g.scan(a.as_bytes());
        g.scan(b.as_bytes());
        assert_eq!(g.usage.total_tokens, Some(7));
    }

    /// Risk 165: the guard frames events on `\n\n` only, so a CRLF-framed (`\r\n\r\n`) stream
    /// yields NO usage (omitted, never invented); the LF-framed control proves the scan is live.
    #[test]
    fn a_crlf_framed_sse_event_yields_no_usage() {
        use super::super::chat::{Chat, Usage};
        let guard = test_guard::<Chat>;
        let event = r#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
        let mut crlf = guard();
        crlf.scan(format!("{event}\r\n\r\ndata: [DONE]\r\n\r\n").as_bytes());
        assert_eq!(crlf.usage, Usage::default());
        let mut lf = guard();
        lf.scan(format!("{event}\n\ndata: [DONE]\n\n").as_bytes());
        assert_eq!(
            lf.usage.total_tokens,
            Some(7),
            "control: LF framing is scanned"
        );
    }
}

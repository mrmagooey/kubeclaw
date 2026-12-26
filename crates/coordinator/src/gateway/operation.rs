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
    /// The usage ledger's view of a read usage (docs/specs/2026-12-01-v2-usage-budgets.md 5.3): `None` = the call carried no usable
    /// usage block (counted as unmeasured, no row).
    fn measured(usage: &Self::Usage, model: &str) -> Option<crate::usage::Measured>;
    /// The body sent upstream (default: the caller's bytes, verbatim). An operation that must change
    /// the request (chat: `stream_options.include_usage`) prepared the replacement while validating.
    fn upstream_body(_parsed: &Self::Parsed, body: bytes::Bytes) -> bytes::Bytes {
        body
    }
    /// True when the stream the CALLER sees must drop the events `is_usage_only_event` names (the
    /// gateway asked for them, the caller did not). They are still scanned for metering.
    fn strips_usage_events(_parsed: &Self::Parsed) -> bool {
        false
    }
    /// One complete SSE event block that carries only the usage the gateway itself requested.
    fn is_usage_only_event(_block: &str) -> bool {
        false
    }
    /// D11: the call's worst case, reserved against the budgets while it is in flight. `body_len` is the caller's body size.
    fn reserve_estimate(parsed: &Self::Parsed, body_len: usize) -> crate::usage::Estimate;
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
    // Step 1: pre-auth permit, then the body cap -- both BEFORE authentication.
    let pre_auth = state.take_pre_auth().inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway request refused");
    })?;
    let bytes = read_capped_body(state, &headers, body).await?;
    // Steps 2-3.
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway request refused before a verified principal"
        );
    })?;
    // The route permit: from here the request holds its pool (and its `via`'s share of it), not a pre-auth slot.
    let permit = state.take_route(super::permits::Pool::Llm, &claims)?;
    drop(pre_auth);
    // Step 3a: cheap, in-memory, before any DB work.
    let parsed = Op::validate(&state.config, &bytes)?;
    // Steps 4-9.
    let admitted = admit(state, claims, Op::target(), Some(Op::quota_kind()), false).await?;
    // The task budget check, for a token that carries a tree: after admission, before the usage budget reservation and before
    // anything goes upstream. It fails closed (`task_spend_gate`).
    task_spend_gate(state, &admitted.claims).await?;
    let ledger = Ledger::of(state, &admitted.claims, &admitted.via, Op::model(&parsed));
    if admitted.claims.tree.is_some() && ledger.is_none() {
        // A call that is checked but cannot be counted would let the tree spend unseen.
        return Err(spend_refusal(crate::task_budget::Refusal::Unavailable));
    }
    // The usage budget check (after authentication, the model allow-list and admission; before anything goes upstream). A refusal is a
    // 429 carrying the budget's reset; a failing budget read fails open (`usage::check`).
    let reservation = match &ledger {
        Some(l) => {
            let estimate = Op::reserve_estimate(&parsed, bytes.len());
            match reserve_budget::<Op>(state, l, &admitted, estimate).await {
                Ok(r) => r,
                Err(refusal) => return Ok(*refusal),
            }
        }
        None => None,
    };
    perform::<Op>(
        state,
        &route,
        admitted,
        parsed,
        bytes,
        headers,
        (permit, ledger.map(|l| l.into_guard(reservation))),
    )
    .await
}

/// The task-spend gate: a token with a `tree` claim may call a model only while its tree is under its ceiling. A token without one is
/// `Ok` with no read. A tree claim that does not parse, a missing row and a read error are all `Unavailable` (fail closed).
async fn task_spend_gate(
    state: &Arc<GatewayState>,
    claims: &kubeclaw_broker::DelegationClaims,
) -> Result<(), Reason> {
    let root = match super::agent_runs::tree_of(claims) {
        Ok(None) => return Ok(()),
        Ok(Some(root)) => root,
        Err(()) => return Err(spend_refusal(crate::task_budget::Refusal::Unavailable)),
    };
    crate::task_budget::check(&state.pool, root)
        .await
        .map_err(|refusal| {
            tracing::info!(target: "gateway.usage", sub = %claims.sub, via = %claims.via, tree = %root, "gateway request refused: {refusal}");
            spend_refusal(refusal)
        })
}

/// Counts a task-spend refusal and maps it to its gateway reason.
fn spend_refusal(refusal: crate::task_budget::Refusal) -> Reason {
    crate::task_budget::count_refusal(&refusal);
    match refusal {
        crate::task_budget::Refusal::Exceeded(metric) => Reason::TaskSpendExceeded(metric),
        crate::task_budget::Refusal::Unavailable => Reason::TaskSpendUnavailable,
    }
}

/// The budget gate (D11): checks every budget that applies against `spent + the other in-flight calls' reservations` and, if all
/// pass, reserves this call's worst case in the same step. `Err` is the finished 429 response; a failing budget read fails open.
async fn reserve_budget<Op: Operation>(
    state: &Arc<GatewayState>,
    l: &Ledger,
    admitted: &super::Admitted,
    estimate: crate::usage::Estimate,
) -> Result<Option<crate::usage::Reservation>, Box<Response>> {
    let now = chrono::Utc::now();
    let amount = estimate.reserved(&state.usage.prices, &l.model);
    crate::usage::check_and_reserve(
        &state.pool,
        &state.reservations,
        l.ctx.principal,
        l.ctx.channel_instance.as_deref(),
        now,
        amount,
    )
    .await
    .map_err(|refused| {
        tracing::info!(target: "gateway.usage", sub = %admitted.claims.sub, via = %admitted.via, "gateway request refused: usage budget reached");
        let reason = Reason::UsageBudgetExceeded {
            retry_after_secs: refused.retry_after_secs(now),
        };
        Box::new(reason.render_with_message(Op::ERROR_SHAPE, &refused.gateway_text()))
    })
}

/// What records one gateway call in the usage ledger: the state (pool and prices), who and what, and the request's model (the id sent
/// upstream, which keys the prices).
struct Ledger {
    state: Arc<GatewayState>,
    ctx: crate::usage::UsageContext,
    model: String,
}

impl Ledger {
    /// `None` when the delegation's `sub` is not a principal id (admission already refused such a token).
    fn of(
        state: &Arc<GatewayState>,
        claims: &kubeclaw_broker::DelegationClaims,
        via: &str,
        model: &str,
    ) -> Option<Ledger> {
        let principal = uuid::Uuid::parse_str(&claims.sub).ok()?;
        let channel_instance = match claims.mode {
            DelegationMode::Turn | DelegationMode::Task => claims.channel_instance.clone(),
            DelegationMode::Service => None,
        };
        Some(Ledger {
            state: state.clone(),
            ctx: crate::usage::UsageContext {
                principal,
                channel_instance,
                conversation_id: None,
                turn_id: claims
                    .turn_id
                    .as_deref()
                    .and_then(|t| uuid::Uuid::parse_str(t).ok()),
                agent_run_id: super::run_of(claims),
                source: kubeclaw_store::usage::Source::Gateway,
                via: Some(via.to_string()),
                tree: super::agent_runs::tree_of(claims).ok().flatten(),
            },
            model: model.to_string(),
        })
    }

    /// The guard that records this call exactly once however the request ends (the response ends, the client disconnects and drops
    /// the handler or the stream): see [`crate::usage::RecordOnDrop`].
    fn into_guard(
        self,
        reservation: Option<crate::usage::Reservation>,
    ) -> crate::usage::RecordOnDrop {
        crate::usage::RecordOnDrop::new(&self.state.pool, &self.state.usage, self.ctx, &self.model)
            .with_reservation(reservation)
    }
}

/// Counts a call that produced no usage when no guard exists for it (a delegation whose `sub` is not a principal id).
fn miss(rec: Option<crate::usage::RecordOnDrop>) {
    match rec {
        // Nothing was measured: the guard counts it unmeasured as it drops.
        Some(r) => drop(r),
        None => crate::usage::unmeasured(kubeclaw_store::usage::Source::Gateway),
    }
}

/// Owns what must live exactly as long as a streamed response: the concurrency permit
/// and the log context. Dropped on normal end AND on client disconnect -- so the permit
/// is released and the line still logs.
struct StreamGuard<Op: Operation> {
    log: RequestLog,
    usage: Op::Usage,
    buf: String,
    scanning: bool,
    /// Where the search for the end of the current event stopped, so a slow stream of small reads never rescans (no O(n^2)).
    cursor: EventCursor,
    /// Records the call when the stream ends (`finish`) or, if the caller dropped it first, when this guard drops.
    ledger: Option<crate::usage::RecordOnDrop>,
    _permit: super::permits::RoutePermit,
}

impl<Op: Operation> StreamGuard<Op> {
    fn new(log: RequestLog, permit: super::permits::RoutePermit) -> Self {
        StreamGuard {
            log,
            usage: Op::Usage::default(),
            buf: String::new(),
            scanning: true,
            cursor: EventCursor::default(),
            ledger: None,
            _permit: permit,
        }
    }

    fn with_ledger(mut self, ledger: Option<crate::usage::RecordOnDrop>) -> Self {
        self.ledger = ledger;
        self
    }

    /// The stream ended (or failed): records the call once, from whatever usage was scanned.
    async fn finish(&mut self) {
        self.scan_tail();
        if let Some(mut l) = self.ledger.take() {
            let m = Op::measured(&self.usage, l.model());
            l.set_measured(m);
            l.finish().await;
        }
    }

    /// The stream ended with an unterminated event (or an undecided trailing `\r`): it is still an event, so its usage is read.
    /// Does nothing once scanning stopped at the buffer bound.
    fn scan_tail(&mut self) {
        if self.scanning && !self.buf.is_empty() {
            Op::scan_sse_block(&self.buf, &mut self.usage);
            self.buf.clear();
            self.cursor = EventCursor::default();
        }
    }

    fn scan(&mut self, chunk: &[u8]) {
        if !self.scanning {
            return;
        }
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        // Drain every COMPLETE event first: one read may carry far more than the bound in
        // finished events, and only the unfinished tail is what the bound is about.
        let mut start = 0;
        while let Some(end) = self.cursor.next_end(self.buf.as_bytes()) {
            Op::scan_sse_block(&self.buf[start..end], &mut self.usage);
            start = end;
        }
        self.buf.drain(..start);
        self.cursor.rebase(start);
        // Bounded like the coordinator's own SSE reader: never abort the
        // caller's stream over a scan problem, just stop scanning.
        if self.buf.len() > crate::llm::common::MAX_SSE_BUFFER_BYTES {
            self.scanning = false;
            self.buf.clear();
        }
    }
}

impl<Op: Operation> Drop for StreamGuard<Op> {
    fn drop(&mut self) {
        Op::log_completed(&self.log, self.usage);
        // The caller dropped the stream before it ended: what usage was already scanned is still recorded (the guard's drop); none is
        // unmeasured.
        if let Some(mut l) = self.ledger.take() {
            let m = Op::measured(&self.usage, l.model());
            l.set_measured(m);
        }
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

/// Finds the ends of SSE events (WHATWG framing): a line ends with `\r\n`, `\n` or a lone `\r`, and an event ends at a blank line,
/// i.e. a line terminator immediately followed by another. Each byte is examined once: the cursor remembers where the search stopped.
#[derive(Default)]
struct EventCursor {
    /// Next byte to examine.
    pos: usize,
    /// The previous thing examined was a line terminator.
    after_terminator: bool,
}

impl EventCursor {
    /// The end offset (after the blank line's terminator) of the next complete event in `buf`, which starts where the last one ended.
    /// A `\r` at the very end of `buf` is undecided (it may be the first half of `\r\n`): the search resumes there on the next read.
    fn next_end(&mut self, buf: &[u8]) -> Option<usize> {
        while self.pos < buf.len() {
            let len = match buf[self.pos] {
                b'\n' => 1,
                b'\r' => match buf.get(self.pos + 1) {
                    Some(b'\n') => 2,
                    Some(_) => 1,
                    None => return None,
                },
                _ => {
                    self.after_terminator = false;
                    self.pos += 1;
                    continue;
                }
            };
            self.pos += len;
            if std::mem::replace(&mut self.after_terminator, true) {
                self.after_terminator = false;
                return Some(self.pos);
            }
        }
        None
    }

    /// `n` bytes were removed from the front of the buffer.
    fn rebase(&mut self, n: usize) {
        self.pos -= n;
    }
}

/// Releases only COMPLETE events (framing as in [`EventCursor`]), holding a partial event back until its end arrives, so a
/// client sees whole events and a cut (D1) lands on an event boundary. It also drops the usage-only events the gateway requested
/// but the caller did not (see `Operation::strips_usage_events`) when `drop_usage` is set. An event that never terminates within
/// the SSE bound turns the holding off: what is held is flushed and the rest is passed through as read (the same bound as the
/// usage scan, which stops there too).
struct EventStripper<Op: Operation> {
    buf: Vec<u8>,
    cursor: EventCursor,
    off: bool,
    drop_usage: bool,
    _op: std::marker::PhantomData<Op>,
}

impl<Op: Operation> Default for EventStripper<Op> {
    fn default() -> Self {
        EventStripper {
            buf: Vec::new(),
            cursor: EventCursor::default(),
            off: false,
            drop_usage: true,
            _op: std::marker::PhantomData,
        }
    }
}

impl<Op: Operation> EventStripper<Op> {
    /// Event-boundary forwarding only: every event, usage-only ones included, reaches the caller.
    fn passthrough() -> Self {
        EventStripper {
            drop_usage: false,
            ..Self::default()
        }
    }

    /// The bytes to send on for one upstream read.
    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.off {
            return chunk.to_vec();
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(end) = self.cursor.next_end(&self.buf) {
            let event = &self.buf[start..end];
            if !(self.drop_usage && Op::is_usage_only_event(&String::from_utf8_lossy(event))) {
                out.extend_from_slice(event);
            }
            start = end;
        }
        self.buf.drain(..start);
        self.cursor.rebase(start);
        if self.buf.len() > crate::llm::common::MAX_SSE_BUFFER_BYTES {
            self.off = true;
            out.append(&mut self.buf);
        }
        out
    }

    /// The unterminated tail left when the upstream ended: released unless it is itself the usage-only chunk. (When the upstream
    /// stream errors instead, the held partial event is dropped with the stripper: the caller's stream ends in an error anyway.)
    fn finish(&mut self) -> Vec<u8> {
        let tail = std::mem::take(&mut self.buf);
        if self.drop_usage && Op::is_usage_only_event(&String::from_utf8_lossy(&tail)) {
            Vec::new()
        } else {
            tail
        }
    }
}

/// The refusal a call ends with when its turn or task ended under it.
fn ended_reason(claims: &kubeclaw_broker::DelegationClaims) -> Reason {
    match claims.mode {
        DelegationMode::Task => Reason::TaskEnded,
        _ => Reason::TurnEnded,
    }
}

/// The terminal SSE `error` event of a stream cut because its turn or task ended, in the route's own error shape (D1): Anthropic
/// `event: error` with `{"type":"error","error":{"type":"api_error","message":...}}`; OpenAI a `data:` line with the error object.
/// The tee only ever forwards whole events, so the terminal event always follows an event boundary.
fn ended_event<Op: Operation>(reason: Reason) -> bytes::Bytes {
    let message = match reason {
        Reason::TaskEnded => "task ended",
        _ => "turn ended",
    };
    let mut out = String::new();
    match Op::ERROR_SHAPE {
        ErrorShape::Anthropic => {
            let e = serde_json::json!({"type": "error", "error": {"type": "api_error", "message": message}});
            out.push_str(&format!("event: error\ndata: {e}\n\n"));
        }
        ErrorShape::OpenAi => {
            let e = serde_json::json!({"error": {"message": message, "type": "server_error", "code": reason.code()}});
            out.push_str(&format!("data: {e}\n\n"));
        }
    }
    bytes::Bytes::from(out)
}

/// The caller's stream: every upstream read passes through the usage scan and the optional stripper;
/// the call is recorded once, before the caller sees the end of the body. Only whole events are forwarded (a partial event is held
/// by `strip` until its end arrives and flushed when the upstream ends cleanly). Each read is raced against `end` (D1): when the
/// turn or task ends first, the usage scanned so far is recorded, the held partial event is dropped, one terminal error event
/// follows the last whole event and the stream closes (dropping the upstream response). The select is biased toward the upstream
/// read, so a source that always has bytes ready (a burst) delays the cut until the burst drains; each wake is one read.
fn tee<Op: Operation>(
    upstream: reqwest::Response,
    mut guard: StreamGuard<Op>,
    mut strip: EventStripper<Op>,
    mut end: super::mcp::EndSignal,
    ended: Reason,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    async_stream::stream! {
        let mut upstream = Box::pin(upstream.bytes_stream());
        loop {
            let chunk = tokio::select! {
                biased; // a read that is already complete is delivered before the cut
                chunk = upstream.next() => chunk,
                () = &mut end => {
                    guard.finish().await;
                    super::metrics::record_stream_cut(Op::NAME, ended.code());
                    yield Ok::<bytes::Bytes, std::io::Error>(ended_event::<Op>(ended));
                    return;
                }
            };
            let Some(chunk) = chunk else { break };
            match chunk {
                Ok(bytes) => {
                    guard.scan(&bytes);
                    let out = strip.push(&bytes);
                    if !out.is_empty() {
                        yield Ok(bytes::Bytes::from(out));
                    }
                }
                Err(e) => {
                    guard.finish().await;
                    yield Err(std::io::Error::other(e));
                    return;
                }
            }
        }
        // The upstream ended: the call is recorded once, here, before the caller sees the end of the body.
        guard.finish().await;
        let tail = strip.finish();
        if !tail.is_empty() {
            yield Ok(bytes::Bytes::from(tail));
        }
    }
}

/// Reads a buffered upstream response to its end, up to `cap` bytes.
async fn read_buffered(
    upstream: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, BufferedFailure> {
    let mut collected: Vec<u8> = Vec::new();
    let mut stream = Box::pin(upstream.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BufferedFailure::Transport)?;
        if collected.len() + chunk.len() > cap {
            return Err(BufferedFailure::Oversize);
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

enum BufferedFailure {
    Transport,
    Oversize,
}

async fn perform<Op: Operation>(
    state: &Arc<GatewayState>,
    route: &UpstreamRoute,
    admitted: super::Admitted,
    parsed: Op::Parsed,
    body: bytes::Bytes,
    headers: HeaderMap,
    (permit, ledger): (
        super::permits::RoutePermit,
        Option<crate::usage::RecordOnDrop>,
    ),
) -> Result<Response, Reason> {
    // The ONLY caller-derived headers that travel upstream.
    let extra = Op::forward_headers(&headers);
    let strip = if Op::strips_usage_events(&parsed) {
        EventStripper::<Op>::default()
    } else {
        EventStripper::<Op>::passthrough()
    };
    let body = Op::upstream_body(&parsed, body);
    // D1: the upstream call and its buffered read end with the caller's turn or task; a stream carries the signal on.
    let ended = ended_reason(&admitted.claims);
    let mut end = super::mcp::end_signal(state, &admitted.claims);
    let forwarded =
        super::mcp::until_end(&mut end, state.upstream.forward(route, body, &extra)).await;
    let upstream = match forwarded {
        None => {
            miss(ledger);
            return Err(ended);
        }
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            // An upstream failure produced no usage block.
            miss(ledger);
            return Err(upstream_failure::<Op>(e));
        }
    };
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
        let guard = StreamGuard::<Op>::new(log, permit).with_ledger(ledger);
        return builder
            .body(Body::from_stream(tee(upstream, guard, strip, end, ended)))
            .map_err(|_| Reason::Internal);
    }

    // Buffered (non-streaming, or any non-2xx): up to the operation's cap, larger -> its oversize refusal.
    let cap = Op::max_response_bytes(state);
    let collected = match super::mcp::until_end(&mut end, read_buffered(upstream, cap)).await {
        None => {
            miss(ledger);
            return Err(ended);
        }
        Some(Ok(c)) => c,
        Some(Err(BufferedFailure::Transport)) => return Err(Reason::UpstreamTransport),
        Some(Err(BufferedFailure::Oversize)) => {
            // The caller gets the oversize refusal (502), so that is the line's status; the
            // request id still correlates with the upstream's logs; no usage is read.
            log.status = 502;
            Op::log_completed(&log, Op::Usage::default());
            miss(ledger);
            return Err(Op::OVERSIZE);
        }
    };
    let usage = if status.is_success() {
        Op::usage_from_body(&collected)
    } else {
        Op::Usage::default()
    };
    Op::log_completed(&log, usage);
    // A non-2xx upstream answer carries no usage: no row (D22'), counted unmeasured. The record runs on its own task, so a client
    // that disconnects while it is written (dropping this handler) cannot lose it.
    match ledger {
        Some(mut l) if status.is_success() => {
            let m = Op::measured(&usage, l.model());
            l.set_measured(m);
            l.finish().await;
        }
        other => miss(other),
    }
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
            crate::gateway::permits::PoolSet::new(&crate::gateway::permits::PoolConfig::default())
                .take(crate::gateway::permits::Pool::Llm, "v")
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
        let n = crate::llm::common::MAX_SSE_BUFFER_BYTES / filler.len() + 10;
        let read = format!("{}{USAGE_EVENT}data: [DONE]\n\n", filler.repeat(n));
        assert!(read.len() > crate::llm::common::MAX_SSE_BUFFER_BYTES);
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
        let junk = "x".repeat(crate::llm::common::MAX_SSE_BUFFER_BYTES + 1);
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

    /// Risk 165 (reworded): every SSE line ending frames events (`\r\n`, `\n`, lone `\r`; a blank line ends one), so CRLF and
    /// mixed-framed streams are metered like LF ones; a `\r\n` split between reads and a trailing `\r` wait for the next byte.
    #[test]
    fn crlf_and_mixed_framed_sse_events_are_metered() {
        use super::super::chat::Chat;
        let event = r#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
        for sep in [
            "\n\n", "\r\n\r\n", "\n\r\n", "\r\n\n", "\r\r", "\r\n\r", "\r\r\n",
        ] {
            let all = format!("{event}{sep}data: [DONE]{sep}");
            for cut in 0..=all.len() {
                let mut g = test_guard::<Chat>();
                g.scan(&all.as_bytes()[..cut]);
                g.scan(&all.as_bytes()[cut..]);
                assert_eq!(g.usage.total_tokens, Some(7), "{sep:?} cut {cut}");
            }
        }
        // no blank line, no event: a lone line ending never frames one
        let mut g = test_guard::<Chat>();
        g.scan(format!("{event}\r\n").as_bytes());
        assert_eq!(g.usage.total_tokens, None);
    }

    #[test]
    fn the_cursor_scans_each_byte_once_and_resumes_after_a_split_crlf() {
        let mut c = EventCursor::default();
        assert_eq!(c.next_end(b"a\r\n\r"), None);
        assert_eq!(
            c.pos, 3,
            "the undecided trailing \\r is where the search resumes"
        );
        assert_eq!(c.next_end(b"a\r\n\r\nb"), Some(5));
        assert_eq!(c.next_end(b"a\r\n\r\nb"), None);
        assert_eq!(c.pos, 6);
    }

    #[test]
    fn the_stripper_releases_whole_events_and_drops_only_the_usage_chunk() {
        use super::super::chat::Chat;
        let usage =
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\n";
        let delta = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\n";
        let all = format!("{delta}{usage}data: [DONE]\n\n");
        // split at every byte: the result is the same
        for cut in 0..all.len() {
            let mut s = EventStripper::<Chat>::default();
            let mut out = s.push(&all.as_bytes()[..cut]);
            out.extend(s.push(&all.as_bytes()[cut..]));
            out.extend(s.finish());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("{delta}data: [DONE]\n\n"),
                "cut {cut}"
            );
        }
        // CRLF framing is stripped too; an unterminated tail is flushed at the end
        let crlf = usage.replace("\n\n", "\r\n\r\n");
        let mut s = EventStripper::<Chat>::default();
        let mut out = s.push(format!("{crlf}data: [DONE]").as_bytes());
        out.extend(s.finish());
        assert_eq!(out, b"data: [DONE]");
    }

    const USAGE_CHUNK: &str =
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\n";

    fn strip_all(reads: &[&[u8]]) -> Vec<u8> {
        use super::super::chat::Chat;
        let mut s = EventStripper::<Chat>::default();
        let mut out = Vec::new();
        for r in reads {
            out.extend(s.push(r));
        }
        out.extend(s.finish());
        out
    }

    /// `\n\r\n` and lone-`\r` framing end events too, and a CRLF split between `\r` and `\n` still frames.
    #[test]
    fn the_stripper_frames_on_every_line_ending() {
        for sep in ["\n\r\n", "\r\n\n", "\r\r", "\r\n\r\n"] {
            let usage = USAGE_CHUNK.replace("\n\n", sep);
            let keep = format!("data: {{\"choices\":[{{}}]}}{sep}");
            let all = format!("{keep}{usage}data: [DONE]{sep}");
            for cut in 0..=all.len() {
                let out = strip_all(&[&all.as_bytes()[..cut], &all.as_bytes()[cut..]]);
                assert_eq!(
                    String::from_utf8(out).unwrap(),
                    format!("{keep}data: [DONE]{sep}"),
                    "{sep:?} cut {cut}"
                );
            }
        }
    }

    /// The usage chunk in the same read as `[DONE]`, comment and keep-alive lines around it, a multi-line `data:` event, and an
    /// unterminated usage tail at the end of the stream.
    #[test]
    fn the_stripper_handles_one_read_comments_multiline_data_and_a_usage_tail() {
        let one_read = format!("{USAGE_CHUNK}data: [DONE]\n\n");
        assert_eq!(strip_all(&[one_read.as_bytes()]), b"data: [DONE]\n\n");
        let noisy = format!(": ping\n\n: a\n: b\n{USAGE_CHUNK}: keep-alive\n\ndata: [DONE]\n\n");
        assert_eq!(
            String::from_utf8(strip_all(&[noisy.as_bytes()])).unwrap(),
            ": ping\n\n: keep-alive\n\ndata: [DONE]\n\n",
            "the usage event goes with its own comment lines; separate keep-alive events stay"
        );
        let multi = "data: {\"choices\":[],\ndata: \"usage\":{\"prompt_tokens\":1}}\n\n";
        assert!(
            strip_all(&[multi.as_bytes()]).is_empty(),
            "multi-line data is joined"
        );
        let tail = USAGE_CHUNK.trim_end();
        let all = format!("data: [DONE]\n\n{tail}");
        assert_eq!(
            strip_all(&[all.as_bytes()]),
            b"data: [DONE]\n\n",
            "an unterminated usage tail is dropped too"
        );
    }

    /// An event that never terminates within the SSE bound flips stripping off for good: later reads pass through untouched, usage
    /// chunk included.
    #[test]
    fn the_stripper_falls_back_to_passthrough_at_the_sse_bound() {
        use super::super::chat::Chat;
        let mut s = EventStripper::<Chat>::default();
        let junk = format!(
            "data: {}",
            "x".repeat(crate::llm::common::MAX_SSE_BUFFER_BYTES + 1)
        );
        assert_eq!(
            s.push(junk.as_bytes()),
            junk.as_bytes(),
            "the held bytes are released"
        );
        assert!(s.off);
        assert_eq!(s.push(USAGE_CHUNK.as_bytes()), USAGE_CHUNK.as_bytes());
        assert!(s.finish().is_empty());
    }

    /// A usage event unterminated at the end of the stream, or ending in an undecided `\r`, is still metered; once scanning stopped at
    /// the buffer bound nothing is read (the usage stays absent, never invented).
    #[test]
    fn an_unterminated_usage_event_at_the_end_of_the_stream_is_measured() {
        use super::super::chat::Chat;
        let event = r#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
        for tail in ["", "\n", "\r", "\n\r", "\r\r", "\r\n"] {
            let mut g = test_guard::<Chat>();
            g.scan(format!("data: [DONE-ish]\n\n{event}{tail}").as_bytes());
            assert_eq!(
                g.usage.total_tokens, None,
                "{tail:?}: not read before the end"
            );
            g.scan_tail();
            assert_eq!(g.usage.total_tokens, Some(7), "{tail:?}");
        }
        let mut g = test_guard::<Chat>();
        g.scan(
            format!(
                "data: {}",
                "x".repeat(crate::llm::common::MAX_SSE_BUFFER_BYTES + 1)
            )
            .as_bytes(),
        );
        assert!(!g.scanning);
        g.scan_tail();
        assert_eq!(
            g.usage.total_tokens, None,
            "the bound stopped scanning for good"
        );
    }
}

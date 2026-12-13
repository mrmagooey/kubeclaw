//! The one server-sent-events protocol of the admin listener (docs/specs/2026-12-06-v2-api-consistency.md convention 10, finding C-19),
//! used by every stream: `/v1/approval-events`, `/v1/activity/events`, their delegated forms and the run event streams.
//!
//! The rules, stated once (docs/ADMIN-API.md "Streams" is the client-facing statement):
//!
//! - Data frames (`snapshot` and the resource events `<resource>.<past participle>`) carry `id: <epoch>-<seq>`; every payload is a JSON
//!   object. `reset` and `session_expired` are control frames without an id, so they never move the client's `Last-Event-ID`.
//! - A fresh stream starts with `snapshot`. `Last-Event-ID` resumes (the events after it, as the caller may see them NOW) when the server
//!   still holds them; otherwise the server sends `reset {"reason"}` and then `snapshot`, and the stream STAYS OPEN. So does a consumer that
//!   fell behind the broadcast (`lagged`). Reasons: `lagged`, `unknown_id` (unparsable or never issued), `expired` (older than what is
//!   held), `restart` (an id of another server process).
//! - A credential that ends is found at the next keepalive: `session_expired {}` and then the stream closes.
//! - `: keepalive` every [`KEEPALIVE`] (a test overrides it). A caller at its cap gets `429 too_many_streams` with `Retry-After`.
//!
//! [`drive`] is the one loop; a stream supplies a [`Feed`] (what its frames are) and a [`Source`] (what wakes it).

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::Event;
use futures::StreamExt;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::AdminError;

/// The keepalive comment interval, which is also how often a stream re-checks its credential.
pub const KEEPALIVE: Duration = Duration::from_secs(15);
/// Event streams open at once in this process, per family (approvals, activity, runs).
pub const MAX_STREAMS: usize = 64;
/// Event streams open at once for one principal, per family.
pub const MAX_STREAMS_PER_PRINCIPAL: usize = 4;
/// Seconds a client is told to wait before it opens another stream at its cap.
const STREAM_RETRY_AFTER_SECS: u32 = 5;

// ---------------------------------------------------------------------------------------------------------------------------------
// Frames

/// Why a stream could not honour a `Last-Event-ID`, or fell behind: the `reason` of a `reset` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    /// This consumer fell behind the broadcast and missed events.
    Lagged,
    /// The id is unparsable, or names an event that was never issued.
    UnknownId,
    /// The id is older than the events the server still holds.
    Expired,
    /// The id belongs to another server process (the epoch differs).
    Restart,
}

impl ResetReason {
    /// Every reason; the `reset` frame schema of the OpenAPI document is built from it.
    pub const ALL: [ResetReason; 4] = [
        ResetReason::Lagged,
        ResetReason::UnknownId,
        ResetReason::Expired,
        ResetReason::Restart,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ResetReason::Lagged => "lagged",
            ResetReason::UnknownId => "unknown_id",
            ResetReason::Expired => "expired",
            ResetReason::Restart => "restart",
        }
    }
}

/// The `id:` of a data frame: `<epoch>-<seq>`.
pub fn event_id(epoch: &str, seq: u64) -> String {
    format!("{epoch}-{seq}")
}

/// A data frame: `id`, the event name and a JSON object body.
pub fn data(id: &str, name: &str, body: &Value) -> Event {
    debug_assert!(body.is_object(), "an SSE payload is a JSON object: {name}");
    Event::default().id(id).event(name).data(body.to_string())
}

/// The `snapshot` frame, with the id of the stream position it reflects.
pub fn snapshot(id: &str, body: &Value) -> Event {
    data(id, "snapshot", body)
}

/// A control frame (no id).
fn control(name: &str, body: &Value) -> Event {
    Event::default().event(name).data(body.to_string())
}

pub fn reset(reason: ResetReason) -> Event {
    control("reset", &json!({ "reason": reason.as_str() }))
}

pub fn session_expired() -> Event {
    control("session_expired", &json!({}))
}

pub fn keepalive() -> Event {
    Event::default().comment("keepalive")
}

/// 429 for a caller at its stream cap, with `Retry-After`. The one constructor for every stream.
pub(crate) fn too_many_streams(what: &str) -> AdminError {
    AdminError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too_many_streams",
        format!("too many {what} event streams are open"),
    )
    .with_retry_after(STREAM_RETRY_AFTER_SECS)
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Last-Event-ID

/// The request's `Last-Event-ID`.
#[derive(Debug, PartialEq, Eq)]
pub enum LastId {
    Absent,
    Malformed,
    At { epoch: String, seq: u64 },
}

pub fn last_event_id(headers: &HeaderMap) -> LastId {
    let Some(raw) = headers.get("last-event-id") else {
        return LastId::Absent;
    };
    let parsed = raw
        .to_str()
        .ok()
        .and_then(|v| v.rsplit_once('-'))
        .and_then(|(epoch, seq)| {
            let seq: u64 = seq.parse().ok()?;
            (!epoch.is_empty()).then(|| LastId::At {
                epoch: epoch.to_string(),
                seq,
            })
        });
    parsed.unwrap_or(LastId::Malformed)
}

/// Why a store of events cannot replay after an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayErr {
    TooOld,
    Future,
}

/// How a stream starts.
#[derive(Debug)]
pub enum Start<R> {
    /// No `Last-Event-ID`: `snapshot` first.
    Fresh,
    /// The events after `after` (`R` is the store's own replay type).
    Replay(R, u64),
    /// `reset {reason}` and then `snapshot`.
    Reset(ResetReason),
}

/// Decides how a stream starts from the request's `Last-Event-ID`, the server's `epoch` and the store's `replay` of the events after a seq.
pub fn decide<R>(
    headers: &HeaderMap,
    epoch: &str,
    replay: impl FnOnce(u64) -> Result<R, ReplayErr>,
) -> Start<R> {
    match last_event_id(headers) {
        LastId::Absent => Start::Fresh,
        LastId::Malformed => Start::Reset(ResetReason::UnknownId),
        LastId::At { epoch: e, .. } if e != epoch => Start::Reset(ResetReason::Restart),
        LastId::At { seq, .. } => match replay(seq) {
            Ok(r) => Start::Replay(r, seq),
            Err(ReplayErr::TooOld) => Start::Reset(ResetReason::Expired),
            Err(ReplayErr::Future) => Start::Reset(ResetReason::UnknownId),
        },
    }
}

/// The `id:` of an approval stream's data frame: the decimal id of the `approval_event` row (HA-D13).
#[allow(dead_code)] // Used by the approval stream routes (HA R8 Task 6).
pub fn numeric_event_id(id: i64) -> String {
    id.to_string()
}

/// The request's `Last-Event-ID` on a stream whose ids are table ids.
#[allow(dead_code)] // Used by the approval stream routes (HA R8 Task 6).
#[derive(Debug, PartialEq, Eq)]
pub enum LastNumeric {
    Absent,
    /// Neither a decimal id nor an old `<epoch>-<seq>` one.
    Malformed,
    /// The `<epoch>-<seq>` shape of a per-process journal (a server that ran before ids were table ids).
    OldEpoch,
    At(i64),
}

/// Parses `^[0-9]{1,18}$` (so the value always fits an `i64`).
#[allow(dead_code)] // Used by the approval stream routes (HA R8 Task 6).
pub fn last_numeric_id(headers: &HeaderMap) -> LastNumeric {
    let Some(raw) = headers.get("last-event-id") else {
        return LastNumeric::Absent;
    };
    let Ok(text) = raw.to_str() else {
        return LastNumeric::Malformed;
    };
    if (1..=18).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit()) {
        return text.parse().map_or(LastNumeric::Malformed, LastNumeric::At);
    }
    match last_event_id(headers) {
        LastId::At { .. } => LastNumeric::OldEpoch,
        _ => LastNumeric::Malformed,
    }
}

/// Like [`decide`] for table ids: an old-format id is `restart`, junk is `unknown_id`, and `bounds` (the store's check of an id against
/// what it holds) maps to `expired` or `unknown_id`.
#[allow(dead_code)] // Used by the approval stream routes (HA R8 Task 6).
pub fn decide_numeric<R>(
    headers: &HeaderMap,
    bounds: impl FnOnce(i64) -> Result<R, ReplayErr>,
) -> Start<R> {
    match last_numeric_id(headers) {
        LastNumeric::Absent => Start::Fresh,
        LastNumeric::Malformed => Start::Reset(ResetReason::UnknownId),
        LastNumeric::OldEpoch => Start::Reset(ResetReason::Restart),
        LastNumeric::At(id) => match bounds(id) {
            Ok(r) => Start::Replay(r, id as u64),
            Err(ReplayErr::TooOld) => Start::Reset(ResetReason::Expired),
            Err(ReplayErr::Future) => Start::Reset(ResetReason::UnknownId),
        },
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The journal

/// One journaled item with its seq.
#[derive(Debug)]
pub struct Sequenced<T> {
    pub seq: u64,
    pub item: T,
}

struct JournalInner<T> {
    seq: u64,
    held: VecDeque<Arc<Sequenced<T>>>,
}

/// A bounded ring of the last events of a stream source, numbered from 1 within one process (`epoch`), and the broadcast of them.
/// Publishing, and subscribing together with reading the head, take one lock, so a subscriber's first event is exactly `head + 1`.
pub struct Journal<T> {
    epoch: String,
    cap: usize,
    inner: Mutex<JournalInner<T>>,
    tx: broadcast::Sender<Arc<Sequenced<T>>>,
}

/// Events a journal holds for replay.
pub const JOURNAL_CAP: usize = 1024;
/// Events the broadcast holds for a slow consumer before it lags.
pub const BROADCAST_CAP: usize = 256;

impl<T> Default for Journal<T> {
    fn default() -> Self {
        Self::with_caps(JOURNAL_CAP, BROADCAST_CAP)
    }
}

impl<T> Journal<T> {
    pub fn with_caps(held: usize, broadcast: usize) -> Self {
        Journal {
            epoch: format!("{:016x}", rand::random::<u64>()),
            cap: held.max(1),
            inner: Mutex::new(JournalInner {
                seq: 0,
                held: VecDeque::new(),
            }),
            tx: broadcast::channel(broadcast.max(1)).0,
        }
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JournalInner<T>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Numbers `item`, keeps it for replay and broadcasts it (no subscriber is not an error). Returns its seq.
    pub fn publish(&self, item: T) -> u64 {
        let mut inner = self.lock();
        inner.seq += 1;
        let entry = Arc::new(Sequenced {
            seq: inner.seq,
            item,
        });
        if inner.held.len() >= self.cap {
            inner.held.pop_front();
        }
        inner.held.push_back(entry.clone());
        let _ = self.tx.send(entry);
        inner.seq
    }

    /// The seq of the newest event (0: none yet).
    pub fn head(&self) -> u64 {
        self.lock().seq
    }

    /// A receiver and the head it starts after: every event with a seq above the head arrives on it.
    pub fn subscribe(&self) -> (broadcast::Receiver<Arc<Sequenced<T>>>, u64) {
        let inner = self.lock();
        (self.tx.subscribe(), inner.seq)
    }

    /// The held events with a seq above `after`, oldest first.
    pub fn replay_after(&self, after: u64) -> Result<Vec<Arc<Sequenced<T>>>, ReplayErr> {
        let inner = self.lock();
        if after > inner.seq {
            return Err(ReplayErr::Future);
        }
        let first_held = inner.seq + 1 - inner.held.len() as u64;
        if after + 1 < first_held {
            return Err(ReplayErr::TooOld);
        }
        Ok(inner
            .held
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect())
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Caps

/// Counts open event streams of one family, in total and per principal.
#[derive(Clone)]
pub struct Streams {
    inner: Arc<StreamsInner>,
}

struct StreamsInner {
    global_cap: usize,
    per_principal_cap: usize,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for Streams {
    fn default() -> Self {
        Self::with_caps(MAX_STREAMS, MAX_STREAMS_PER_PRINCIPAL)
    }
}

impl Streams {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(StreamsInner {
                global_cap: global,
                per_principal_cap: per_principal,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// A permit for one more stream, or `None` at either cap.
    pub(crate) fn acquire(&self, principal: PrincipalId) -> Option<StreamPermit> {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.1.get(&principal.0).copied().unwrap_or(0);
        if open.0 >= self.inner.global_cap || mine >= self.inner.per_principal_cap {
            return None;
        }
        open.0 += 1;
        open.1.insert(principal.0, mine + 1);
        Some(StreamPermit {
            inner: self.inner.clone(),
            principal: principal.0,
        })
    }

    /// Streams open now (tests).
    pub fn open(&self) -> usize {
        self.inner.open.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Held by a stream for its whole life; dropping it frees the slot.
pub(crate) struct StreamPermit {
    inner: Arc<StreamsInner>,
    principal: Uuid,
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        open.0 = open.0.saturating_sub(1);
        if let Some(n) = open.1.get_mut(&self.principal) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.principal);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The loop

/// What one wake-up of a stream produces: frames to send, and whether the stream is over (a normal close, after the frames).
#[derive(Default)]
pub struct Out {
    pub frames: Vec<Event>,
    pub end: bool,
}

impl Out {
    pub fn frames(frames: Vec<Event>) -> Out {
        Out { frames, end: false }
    }

    pub fn one(frame: Event) -> Out {
        Out::frames(vec![frame])
    }

    pub fn ended(frames: Vec<Event>) -> Out {
        Out { frames, end: true }
    }
}

/// One wake-up of a [`Source`].
pub enum Recv<T> {
    Item(T),
    /// The consumer fell behind: events were missed.
    Lagged,
    /// The source is gone (the process is shutting down).
    Closed,
}

/// What wakes a stream.
#[async_trait]
pub trait Source: Send + 'static {
    type Item: Send + 'static;
    async fn recv(&mut self) -> Recv<Self::Item>;
}

#[async_trait]
impl<T: Clone + Send + 'static> Source for broadcast::Receiver<T> {
    type Item = T;

    async fn recv(&mut self) -> Recv<T> {
        match broadcast::Receiver::recv(self).await {
            Ok(item) => Recv::Item(item),
            Err(broadcast::error::RecvError::Lagged(_)) => Recv::Lagged,
            Err(broadcast::error::RecvError::Closed) => Recv::Closed,
        }
    }
}

/// What a stream's frames are.
#[async_trait]
pub trait Feed<I: Send + 'static>: Send + 'static {
    /// The frames for one item of the source (nothing when the caller may not see it).
    async fn on_item(&mut self, item: I) -> Out;
    /// The consumer fell behind the broadcast. A stream with state to re-read answers `reset {"reason":"lagged"}` and then a `snapshot`
    /// of state read NOW, under the visibility rules NOW (see [`lagged`]); a stream that observes a row may instead just look again.
    async fn on_lag(&mut self) -> Out;
    /// A keepalive tick: re-checks the credential. `None` means the credential ended (the driver sends `session_expired` and closes);
    /// else the frames to send after the keepalive comment.
    async fn on_keepalive(&mut self) -> Option<Out>;
    /// The periodic poll of a stream that has one (see [`Timing::poll`]).
    async fn on_poll(&mut self) -> Out {
        Out::default()
    }
}

/// The answer to a lag: `reset {"reason":"lagged"}` and then `snapshot_frames`.
pub fn lagged(snapshot_frames: Vec<Event>) -> Out {
    let mut frames = vec![reset(ResetReason::Lagged)];
    frames.extend(snapshot_frames);
    Out::frames(frames)
}

/// How long a stream waits for a client that is not reading before it gives up on it.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// The timers of a stream.
#[derive(Clone, Copy)]
pub struct Timing {
    pub keepalive: Duration,
    /// A stream that observes state no source announces (run status) re-reads it at this interval.
    pub poll: Option<Duration>,
    /// A frame (a keepalive too) that cannot be handed to the client within this time ends the stream and frees its permit.
    pub write_timeout: Duration,
}

impl Timing {
    pub fn keepalive(keepalive: Duration) -> Timing {
        Timing {
            keepalive,
            poll: None,
            write_timeout: WRITE_TIMEOUT,
        }
    }
}

/// Frames waiting for the client before the stream task blocks on it.
const OUTBOX: usize = 8;

/// The sending side of a stream: a bounded outbox with a write timeout.
struct Writer {
    tx: tokio::sync::mpsc::Sender<Event>,
    timeout: Duration,
}

impl Writer {
    /// False when the stream is over: the client went away, or did not read for the write timeout.
    async fn send(&self, frame: Event) -> bool {
        match self.tx.send_timeout(frame, self.timeout).await {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::SendTimeoutError::Timeout(_)) => {
                tracing::warn!(
                    "event stream closed: the client did not read for {:?}",
                    self.timeout
                );
                false
            }
            Err(_) => false,
        }
    }

    async fn send_all(&self, frames: Vec<Event>) -> bool {
        for f in frames {
            if !self.send(f).await {
                return false;
            }
        }
        true
    }
}

/// The stream: the `first` frames, then wake-ups until the feed ends, the credential ends, the source closes, the client stops reading
/// (write timeout) or the process shuts down. The loop runs in its own task, so a client that stops reading is noticed by the timeout and
/// not only when the connection closes; the permit is held for the task's whole life.
pub(crate) fn drive<S, F>(
    source: S,
    feed: F,
    first: Vec<Event>,
    permit: StreamPermit,
    timing: Timing,
) -> impl futures::Stream<Item = Result<Event, Infallible>>
where
    S: Source,
    F: Feed<S::Item>,
{
    let (tx, rx) = tokio::sync::mpsc::channel(OUTBOX);
    let writer = Writer {
        tx,
        timeout: timing.write_timeout,
    };
    tokio::spawn(async move {
        let _permit = permit;
        run(
            source,
            feed,
            first,
            timing,
            writer,
            crate::supervise::shutdown_handle(),
        )
        .await;
    });
    tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok)
}

async fn run<S, F>(
    mut source: S,
    mut feed: F,
    first: Vec<Event>,
    timing: Timing,
    out: Writer,
    shutdown: Option<kubeclaw_broker::shutdown::Shutdown>,
) where
    S: Source,
    F: Feed<S::Item>,
{
    if !out.send_all(first).await {
        return;
    }
    let start = tokio::time::Instant::now();
    let mut tick = tokio::time::interval_at(start + timing.keepalive, timing.keepalive);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut poll = timing.poll.map(|p| {
        let mut i = tokio::time::interval_at(start + p, p);
        i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        i
    });
    let shutdown = async move {
        match shutdown {
            Some(s) => s.wait().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(shutdown);
    loop {
        let step = tokio::select! {
            // The client went away while the stream was idle.
            _ = out.tx.closed() => return,
            // Draining: end promptly; the client reconnects to the next process.
            _ = &mut shutdown => return,
            r = source.recv() => match r {
                Recv::Item(item) => feed.on_item(item).await,
                Recv::Lagged => feed.on_lag().await,
                Recv::Closed => return,
            },
            _ = async { match poll.as_mut() { Some(p) => { p.tick().await; } None => std::future::pending::<()>().await } } => feed.on_poll().await,
            _ = tick.tick() => match feed.on_keepalive().await {
                Some(next) => {
                    if !out.send(keepalive()).await {
                        return;
                    }
                    next
                }
                None => {
                    let _ = out.send(session_expired()).await;
                    return;
                }
            },
        };
        if !out.send_all(step.frames).await || step.end {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn headers(id: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(id) = id {
            h.insert("last-event-id", id.parse().unwrap());
        }
        h
    }

    #[test]
    fn numeric_ids_round_trip_and_are_at_most_18_digits() {
        assert_eq!(numeric_event_id(42), "42");
        assert_eq!(last_numeric_id(&headers(None)), LastNumeric::Absent);
        assert_eq!(last_numeric_id(&headers(Some("42"))), LastNumeric::At(42));
        assert_eq!(last_numeric_id(&headers(Some("0"))), LastNumeric::At(0));
        let max = "9".repeat(18);
        assert_eq!(
            last_numeric_id(&headers(Some(&max))),
            LastNumeric::At(999_999_999_999_999_999)
        );
        assert_eq!(numeric_event_id(999_999_999_999_999_999), max);
        let too_long = "9".repeat(19);
        assert_eq!(
            last_numeric_id(&headers(Some(&too_long))),
            LastNumeric::Malformed
        );
    }

    #[test]
    fn an_old_epoch_id_is_old_epoch_and_junk_is_malformed() {
        assert_eq!(
            last_numeric_id(&headers(Some("1f3a9c-12"))),
            LastNumeric::OldEpoch
        );
        assert_eq!(
            last_numeric_id(&headers(Some("7-7"))),
            LastNumeric::OldEpoch
        );
        for junk in ["abc", "-5", "+5", "4 2", "", "1.5", "e-x"] {
            assert_eq!(
                last_numeric_id(&headers(Some(junk))),
                LastNumeric::Malformed,
                "{junk:?}"
            );
        }
    }

    #[test]
    fn decide_numeric_maps_every_start() {
        let ok = |id: i64| Ok::<_, ReplayErr>(id * 2);
        assert!(matches!(decide_numeric(&headers(None), ok), Start::Fresh));
        assert!(matches!(
            decide_numeric(&headers(Some("5")), ok),
            Start::Replay(10, 5)
        ));
        assert!(matches!(
            decide_numeric(&headers(Some("abc")), ok),
            Start::Reset(ResetReason::UnknownId)
        ));
        assert!(matches!(
            decide_numeric(&headers(Some("e-5")), ok),
            Start::Reset(ResetReason::Restart)
        ));
        let old = |_| Err::<i64, _>(ReplayErr::TooOld);
        assert!(matches!(
            decide_numeric(&headers(Some("5")), old),
            Start::Reset(ResetReason::Expired)
        ));
        let future = |_| Err::<i64, _>(ReplayErr::Future);
        assert!(matches!(
            decide_numeric(&headers(Some("5")), future),
            Start::Reset(ResetReason::UnknownId)
        ));
    }

    #[test]
    fn a_journal_numbers_events_from_one_and_replays_after_an_id() {
        let j = Journal::<&str>::default();
        assert_eq!(j.head(), 0);
        assert_eq!(
            j.replay_after(0).unwrap().len(),
            0,
            "nothing held, nothing missed"
        );
        assert_eq!([j.publish("a"), j.publish("b"), j.publish("c")], [1, 2, 3]);
        let after1: Vec<_> = j
            .replay_after(1)
            .unwrap()
            .iter()
            .map(|e| (e.seq, e.item))
            .collect();
        assert_eq!(after1, [(2, "b"), (3, "c")]);
        assert!(
            j.replay_after(3).unwrap().is_empty(),
            "the newest id misses nothing"
        );
        assert_eq!(j.replay_after(4).unwrap_err(), ReplayErr::Future);
    }

    #[test]
    fn a_journal_forgets_the_oldest_and_says_so() {
        let j = Journal::<u32>::with_caps(3, 8);
        for n in 0..5 {
            j.publish(n);
        }
        // Held: seq 3, 4, 5.
        assert_eq!(
            j.replay_after(2).unwrap().len(),
            3,
            "after 2 is exactly what is held"
        );
        assert_eq!(j.replay_after(1).unwrap_err(), ReplayErr::TooOld);
        assert_eq!(j.replay_after(0).unwrap_err(), ReplayErr::TooOld);
    }

    #[tokio::test]
    async fn a_subscriber_starts_exactly_after_the_head() {
        let j = Journal::<u32>::default();
        j.publish(1);
        let (mut rx, head) = j.subscribe();
        assert_eq!(head, 1);
        j.publish(2);
        assert_eq!(rx.recv().await.unwrap().seq, 2);
    }

    #[test]
    fn the_start_is_fresh_a_replay_or_a_reset_with_a_reason() {
        let ok = |_: u64| -> Result<&str, ReplayErr> { Ok("events") };
        assert!(matches!(decide(&headers(None), "e1", ok), Start::Fresh));
        assert!(matches!(
            decide(&headers(Some("e1-5")), "e1", ok),
            Start::Replay("events", 5)
        ));
        for (id, reason) in [
            ("garbage", ResetReason::UnknownId),
            ("e1-x", ResetReason::UnknownId),
            ("-5", ResetReason::UnknownId),
            ("e2-5", ResetReason::Restart),
        ] {
            assert!(
                matches!(decide(&headers(Some(id)), "e1", ok), Start::Reset(r) if r == reason),
                "{id}"
            );
        }
        let old = |_: u64| -> Result<&str, ReplayErr> { Err(ReplayErr::TooOld) };
        assert!(matches!(
            decide(&headers(Some("e1-1")), "e1", old),
            Start::Reset(ResetReason::Expired)
        ));
        let future = |_: u64| -> Result<&str, ReplayErr> { Err(ReplayErr::Future) };
        assert!(matches!(
            decide(&headers(Some("e1-99")), "e1", future),
            Start::Reset(ResetReason::UnknownId)
        ));
        // An epoch that itself contains a dash still parses on its last one.
        assert_eq!(
            last_event_id(&headers(Some("a-b-7"))),
            LastId::At {
                epoch: "a-b".into(),
                seq: 7
            }
        );
    }

    #[test]
    fn data_frames_carry_an_id_and_control_frames_do_not() {
        let rendered = |e: Event| format!("{e:?}");
        assert!(rendered(data("e-1", "approval.created", &json!({}))).contains("e-1"));
        assert!(
            !rendered(reset(ResetReason::Lagged)).contains("id"),
            "reset has no id"
        );
        assert!(!rendered(session_expired()).contains("id"));
        let reasons: Vec<_> = ResetReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(reasons, ["lagged", "unknown_id", "expired", "restart"]);
    }

    /// A feed that records what it was asked and says what it is told to.
    struct Probe {
        keepalives: u32,
        expire_after: u32,
    }

    #[async_trait]
    impl Feed<u32> for Probe {
        async fn on_item(&mut self, item: u32) -> Out {
            Out::one(data(&format!("p-{item}"), "n.seen", &json!({ "n": item })))
        }

        async fn on_lag(&mut self) -> Out {
            lagged(vec![snapshot("p-0", &json!({ "items": [] }))])
        }

        async fn on_keepalive(&mut self) -> Option<Out> {
            self.keepalives += 1;
            (self.keepalives < self.expire_after).then(Out::default)
        }
    }

    fn permit() -> StreamPermit {
        Streams::default()
            .acquire(PrincipalId(Uuid::new_v4()))
            .unwrap()
    }

    async fn names(
        stream: impl futures::Stream<Item = Result<Event, Infallible>>,
        n: usize,
    ) -> Vec<String> {
        futures::pin_mut!(stream);
        let mut out = Vec::new();
        while let Some(Ok(e)) = stream.next().await {
            let s = format!("{e:?}");
            out.push(s);
            if out.len() == n {
                break;
            }
        }
        out
    }

    #[tokio::test]
    async fn a_lagging_consumer_gets_reset_and_snapshot_and_the_stream_stays_open() {
        let (tx, rx) = broadcast::channel::<u32>(2);
        for n in 0..10 {
            tx.send(n).unwrap();
        }
        let s = drive(
            rx,
            Probe {
                keepalives: 0,
                expire_after: 99,
            },
            vec![],
            permit(),
            Timing::keepalive(Duration::from_secs(60)),
        );
        let frames = names(s, 4).await;
        assert!(
            frames[0].contains("reset") && frames[0].contains("lagged"),
            "{frames:?}"
        );
        assert!(frames[1].contains("snapshot"), "{frames:?}");
        assert!(
            frames[2].contains("n.seen"),
            "it keeps delivering after the snapshot: {frames:?}"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn an_ended_credential_sends_session_expired_and_then_closes_after_a_keepalive() {
        let (tx, rx) = broadcast::channel::<u32>(2);
        let s = drive(
            rx,
            Probe {
                keepalives: 0,
                expire_after: 2,
            },
            vec![],
            permit(),
            Timing::keepalive(Duration::from_millis(20)),
        );
        futures::pin_mut!(s);
        let mut seen = Vec::new();
        while let Some(Ok(e)) = s.next().await {
            seen.push(format!("{e:?}"));
        }
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].contains("keepalive"), "{seen:?}");
        assert!(seen[1].contains("session_expired"), "{seen:?}");
        drop(tx);
    }

    #[tokio::test]
    async fn a_poll_runs_at_its_interval_and_an_end_closes_the_stream() {
        struct Poller(u32);
        #[async_trait]
        impl Feed<u32> for Poller {
            async fn on_item(&mut self, _: u32) -> Out {
                Out::default()
            }
            async fn on_lag(&mut self) -> Out {
                Out::default()
            }
            async fn on_keepalive(&mut self) -> Option<Out> {
                Some(Out::default())
            }
            async fn on_poll(&mut self) -> Out {
                self.0 += 1;
                let frame = data(&format!("p-{}", self.0), "run.updated", &json!({}));
                if self.0 == 3 {
                    Out::ended(vec![frame])
                } else {
                    Out::one(frame)
                }
            }
        }
        let (tx, rx) = broadcast::channel::<u32>(2);
        let timing = Timing {
            keepalive: Duration::from_secs(60),
            poll: Some(Duration::from_millis(10)),
            write_timeout: WRITE_TIMEOUT,
        };
        let s = drive(rx, Poller(0), vec![], permit(), timing);
        futures::pin_mut!(s);
        let mut n = 0;
        while let Some(Ok(_)) = s.next().await {
            n += 1;
        }
        assert_eq!(n, 3);
        drop(tx);
    }

    #[test]
    fn the_keepalive_default_is_fifteen_seconds_and_a_stalled_write_is_bounded() {
        assert_eq!(KEEPALIVE, Duration::from_secs(15));
        assert_eq!(WRITE_TIMEOUT, Duration::from_secs(60));
        assert_eq!(Timing::keepalive(KEEPALIVE).write_timeout, WRITE_TIMEOUT);
    }

    /// A client that stops reading (its stream is held but never polled) must not hold a permit forever: the keepalives fill the outbox,
    /// the next write waits the write timeout, and the stream task ends and frees the permit.
    #[tokio::test]
    async fn a_client_that_stops_reading_loses_its_stream_after_the_write_timeout() {
        let streams = Streams::default();
        let held = streams.acquire(PrincipalId(Uuid::new_v4())).unwrap();
        let (tx, rx) = broadcast::channel::<u32>(2);
        let timing = Timing {
            write_timeout: Duration::from_millis(50),
            ..Timing::keepalive(Duration::from_millis(5))
        };
        let _unread = drive(
            rx,
            Probe {
                keepalives: 0,
                expire_after: u32::MAX,
            },
            vec![],
            held,
            timing,
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while streams.open() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stalled stream was ended and its permit freed");
        drop(tx);
    }

    /// The shutdown arm ends a stream that is otherwise idle (nothing wakes it: no item, a long keepalive, no poll).
    #[tokio::test]
    async fn a_stream_ends_when_the_process_shuts_down() {
        let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        let (tx, rx) = broadcast::channel::<u32>(2);
        let (out, _client) = tokio::sync::mpsc::channel(8);
        let writer = Writer {
            tx: out,
            timeout: WRITE_TIMEOUT,
        };
        let task = tokio::spawn(run(
            rx,
            Probe {
                keepalives: 0,
                expire_after: u32::MAX,
            },
            vec![],
            Timing::keepalive(Duration::from_secs(3600)),
            writer,
            Some(shutdown),
        ));
        trigger.fire();
        tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the stream ended on the shutdown signal")
            .unwrap();
        drop(tx);
    }

    #[test]
    fn stream_permits_cap_per_principal_and_per_process_and_free_on_drop() {
        let streams = Streams::with_caps(3, 2);
        let (a, b) = (
            PrincipalId(Uuid::from_u128(1)),
            PrincipalId(Uuid::from_u128(2)),
        );
        let p1 = streams.acquire(a).unwrap();
        let _p2 = streams.acquire(a).unwrap();
        assert!(streams.acquire(a).is_none(), "per principal");
        let _p3 = streams.acquire(b).unwrap();
        assert!(streams.acquire(b).is_none(), "per process");
        assert_eq!(streams.open(), 3);
        drop(p1);
        assert!(streams.acquire(b).is_some());
    }

    #[test]
    fn a_cap_answers_429_with_retry_after() {
        let e = too_many_streams("approval");
        assert_eq!(
            (e.status.as_u16(), e.code.as_str()),
            (429, "too_many_streams")
        );
        assert_eq!(e.retry_after_secs, Some(STREAM_RETRY_AFTER_SECS));
    }
}

#[cfg(test)]
mod all_lists_resetreason {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `ResetReason::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: ResetReason) -> usize {
        match v {
            ResetReason::Lagged => 0,
            ResetReason::UnknownId => 1,
            ResetReason::Expired => 2,
            ResetReason::Restart => 3,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = ResetReason::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..4).collect::<Vec<_>>());
    }
}

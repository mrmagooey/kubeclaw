//! Egress visibility, cycle E1 (docs/specs/2026-12-09-v2-egress-visibility.md, V1/V2/V3).
//!
//! * [`Reason`]: the one closed set of reasons for every broker refusal or failure site (V1).
//! * [`Who`]: the token identity every audit line carries (`principal=`, `workload=`, and `turn=` where known).
//! * [`Reporter`]: two bounded, asynchronous queues of denied/failed attempts (attempts with a workload: 1024; without:
//!   256, so unauthenticated noise cannot evict attributed events), flushed to the coordinator gateway as
//!   `POST /v1/egress-events` batches (V2). It never delays a proxied request: [`report`] takes a short in-memory lock and
//!   returns; delivery runs on its own task. A full queue drops its OLDEST event and counts it in
//!   `kubeclaw_broker_egress_events_dropped_total{kind}`. Identical events (same entry, dest, reason, workload, principal, turn) in one
//!   flush are folded into one carrying `count`. A send that fails for a transient reason (network error, 5xx, 408, 429) requeues the batch at the front and the next
//!   attempt backs off from 200 ms to 30 s with jitter, resetting on success; a batch the coordinator rejects (any other
//!   4xx) is dropped and counted as `kind="rejected"`, so it can never block newer events. There is NO final flush on shutdown: queued events die
//!   with the process.
//!
//! The wire shape is `{"events":[{"entry","dest","reason","workload","principal","turn","at","count"}]}`; `dest` is
//! `host:port` or `ip:port` (IPv6 bracketed) and nothing else (never a path or query), `workload`, `principal` and `turn`
//! are `null` when the attempt had no (verified) token or the token carried none (`principal` and `turn` are cut to 128
//! bytes), `at` is RFC 3339 UTC, `count` (at least 1) is the number of identical attempts folded into the event. The
//! bearer is an `egress-report` token minted from the broker's own keyring, at most every 60 s
//! (`token::EGRESS_REPORT_TTL_SECS` = 120 s).
//!
//! Scope: only refusals and failures that write an audit line with a reason and a `host:port` are reported. Not reported
//! (stderr only, or not audited at all): denials on the `/verify` route; the pre-existing unaudited refusals (404 for an
//! unknown catalog entry, a path-traversal 400, a Tunnel or Verify entry reached over plain HTTP, a Tunnel entry that has a
//! `credential_ref`); and any attempt whose destination is not a valid `host:port`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::Notify;

use crate::catalog::{CatalogEntry, Destination};
use crate::token::{Claims, KeyRing};

/// The closed reason set of spec V1. Every refusal or failure site of the broker maps to exactly one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    NotAdmitted,
    InvalidToken,
    NoCredential,
    DenyList,
    DnsFailed,
    RedirectRefused,
    CapReached,
    DialFailed,
    UpstreamError,
    TlsFailed,
    NotIpv4,
    /// E3: a CNI (Cilium/Hubble) policy drop. Only the flow reader reports it, as `source: cni`; the broker never constructs it, and the
    /// coordinator accepts it from no other source.
    NetworkPolicy,
    /// A credential position (body, basic, json_body) the data plane cannot stamp. Only the Envoy plane's adapter reports it, per request
    /// (403 `credential position not supported by this data plane`); the Rust plane can stamp bodies and never constructs it.
    UnsupportedPosition,
    /// A scoped token's destination (name, address or port) lies outside its task target scope
    /// (docs/specs/2026-12-24-v2-task-target-scope.md TS24). Written only by `decision::scope::refuse`.
    OutOfScope,
    /// A request's method or path is refused by the request rules of the entry (layer `catalog`) or of the task target scope
    /// (layer `scope`). Written only by `decision::scope::refuse`.
    PathNotAllowed,
    /// A Job token whose Job has ended (the registry says it is no longer live).
    JobEnded,
    /// A Job token whose Job the registry does not know.
    JobUnknown,
    /// The job registry could not be reached and no recent answer covers the token.
    RegistryUnavailable,
    /// A Job token presented from a pod other than the one registered for its Job.
    PeerMismatch,
    /// A Job token whose Job is live but whose pod address is not registered yet.
    PeerUnregistered,
}

impl Reason {
    /// Every value, for the tests.
    pub const ALL: [Reason; 20] = [
        Reason::NotAdmitted,
        Reason::InvalidToken,
        Reason::NoCredential,
        Reason::DenyList,
        Reason::DnsFailed,
        Reason::RedirectRefused,
        Reason::CapReached,
        Reason::DialFailed,
        Reason::UpstreamError,
        Reason::TlsFailed,
        Reason::NotIpv4,
        Reason::NetworkPolicy,
        Reason::UnsupportedPosition,
        Reason::OutOfScope,
        Reason::PathNotAllowed,
        Reason::JobEnded,
        Reason::JobUnknown,
        Reason::RegistryUnavailable,
        Reason::PeerMismatch,
        Reason::PeerUnregistered,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NotAdmitted => "not_admitted",
            Reason::InvalidToken => "invalid_token",
            Reason::NoCredential => "no_credential",
            Reason::DenyList => "deny_list",
            Reason::DnsFailed => "dns_failed",
            Reason::RedirectRefused => "redirect_refused",
            Reason::CapReached => "cap_reached",
            Reason::DialFailed => "dial_failed",
            Reason::UpstreamError => "upstream_error",
            Reason::TlsFailed => "tls_failed",
            Reason::NotIpv4 => "not_ipv4",
            Reason::NetworkPolicy => "network_policy",
            Reason::UnsupportedPosition => "unsupported_position",
            Reason::OutOfScope => "out_of_scope",
            Reason::PathNotAllowed => "path_not_allowed",
            Reason::JobEnded => "job_ended",
            Reason::JobUnknown => "job_unknown",
            Reason::RegistryUnavailable => "registry_unavailable",
            Reason::PeerMismatch => "peer_mismatch",
            Reason::PeerUnregistered => "peer_unregistered",
        }
    }
}

/// The reason word of an audit line: the enum value, or `-` for an allowed request.
pub(crate) fn reason_word(reason: Option<Reason>) -> &'static str {
    reason.map_or("-", Reason::as_str)
}

/// Why a request was refused by request rules: the fields a `path_not_allowed` audit line adds after `scope_root`
/// (docs/specs/2026-12-24-v2-task-target-scope.md TS25). There is deliberately no slot for a path or query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalNote {
    /// `scope` or `catalog`: whose rules refused.
    pub layer: &'static str,
    /// The request method (request-influenced: escaped when written).
    pub method: String,
    /// `deny:<n>`, `allow-miss` or `hygiene:<kind>`.
    pub rule: String,
}

/// Who an audit line is about, borrowed from a verified token or the anonymous placeholders. An empty `turn` is none;
/// an empty `scope_root` is an unscoped token.
#[derive(Debug, Clone, Copy)]
pub struct Who<'a> {
    pub principal: &'a str,
    pub workload: &'a str,
    pub turn: &'a str,
    pub scope_root: &'a str,
    pub note: Option<&'a RefusalNote>,
}

impl<'a> Who<'a> {
    /// No (verified) token: nothing to attribute.
    pub const ANON: Who<'static> = Who {
        principal: "anonymous",
        workload: "-",
        turn: "",
        scope_root: "",
        note: None,
    };

    pub fn of(c: &'a Claims) -> Who<'a> {
        Who {
            principal: &c.sub,
            workload: &c.workload,
            turn: &c.tid,
            scope_root: c.tsc.as_ref().map_or("", |t| t.root.as_str()),
            note: None,
        }
    }

    /// A principal with no workload or turn (tests, and callers that only know the subject).
    pub fn named(principal: &'a str) -> Who<'a> {
        Who {
            principal,
            workload: "-",
            turn: "",
            scope_root: "",
            note: None,
        }
    }

    pub fn of_actor(a: &'a Actor) -> Who<'a> {
        Who {
            principal: &a.principal,
            workload: &a.workload,
            turn: &a.turn,
            scope_root: &a.scope_root,
            note: None,
        }
    }

    /// This identity with a refusal note, for the one audit line of a request-rule refusal.
    pub fn with_note(self, note: &'a RefusalNote) -> Who<'a> {
        Who {
            note: Some(note),
            ..self
        }
    }

    /// The tail every audit line ends with: `""` for an unscoped token without a note (an unscoped line is byte-identical to
    /// today's), else ` scope_root=<uuid>` and, for a request-rule refusal, ` layer=.. method=.. rule=..`.
    pub(crate) fn scope_suffix(&self) -> String {
        use crate::proxy::escape_for_audit_line as esc;
        let mut out = String::new();
        if !self.scope_root.is_empty() {
            out.push_str(" scope_root=");
            out.push_str(&esc(self.scope_root));
        }
        if let Some(n) = self.note {
            out.push_str(&format!(
                " layer={} method={} rule={}",
                n.layer,
                esc(&n.method),
                esc(&n.rule)
            ));
        }
        out
    }
}

/// The owned form of [`Who`], for handlers that carry the identity across awaits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Actor {
    pub principal: String,
    pub workload: String,
    pub turn: String,
    /// The task scope root of a scoped token, empty when unscoped.
    pub scope_root: String,
}

impl Actor {
    pub fn of(c: &Claims) -> Actor {
        Actor {
            principal: c.sub.clone(),
            workload: c.workload.clone(),
            turn: c.tid.clone(),
            scope_root: c.tsc.as_ref().map_or_else(String::new, |t| t.root.clone()),
        }
    }

    /// `None` is anonymous.
    pub fn who(actor: &Option<Actor>) -> Who<'_> {
        actor.as_ref().map_or(Who::ANON, Who::of_actor)
    }
}

/// One denied or failed attempt, as posted. `count` is how many identical attempts (same `entry`, `dest`, `reason`,
/// `workload`, `principal`, `turn`) were folded into this event within one flush window; at least 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub entry: String,
    pub dest: String,
    pub reason: &'static str,
    pub workload: Option<String>,
    pub principal: Option<String>,
    pub turn: Option<String>,
    pub at: String,
    pub count: u32,
}

/// Most events one POST carries (spec V4: at most 100 items per batch).
pub const MAX_BATCH: usize = 100;
/// Events held in memory for attempts that carry a workload before the oldest are dropped.
pub const ATTRIBUTED_CAPACITY: usize = 1024;
/// Events held for attempts with no workload (no verified token): a flood of them can never evict attributed ones.
pub const ANONYMOUS_CAPACITY: usize = 256;
/// After a flush, the next one waits this long (spec V2: the first event flushes at once, then at most every 200 ms).
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// After a failed send the wait doubles from [`FLUSH_INTERVAL`] up to this, with jitter, and resets on success.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A minted `egress-report` token is reused for this long (spec V3: minted at most every 60 s).
pub const TOKEN_REUSE: Duration = Duration::from_secs(60);

/// Why a literal-IP `Host` entry was refused: an IPv6 literal because the broker dials IPv4 only, an IPv4 one by the deny-list.
pub(crate) fn literal_denial_reason(host: &str) -> Reason {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        Reason::NotIpv4
    } else {
        Reason::DenyList
    }
}

/// `host:port`, with an IPv6 literal bracketed.
pub(crate) fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `dest` is `host:port` or `ip:port` only, at most 255 bytes: no path, query, userinfo, whitespace or control character.
pub(crate) fn is_host_port(dest: &str) -> bool {
    if dest.is_empty() || dest.len() > 255 {
        return false;
    }
    let Some((host, port)) = dest.rsplit_once(':') else {
        return false;
    };
    if port.is_empty()
        || port.len() > 5
        || !port.bytes().all(|b| b.is_ascii_digit())
        || port.parse::<u32>().map_or(true, |p| p > 65535)
    {
        return false;
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

#[derive(Default)]
struct Queues {
    attributed: VecDeque<Event>,
    anonymous: VecDeque<Event>,
}

type DedupKey = (
    String,
    String,
    &'static str,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The bounded queues. `push` never blocks and never awaits.
pub struct Reporter {
    queues: Mutex<Queues>,
    attributed_cap: usize,
    anonymous_cap: usize,
    wake: Notify,
    dropped: AtomicU64,
}

impl Reporter {
    pub fn new(attributed_cap: usize, anonymous_cap: usize) -> Arc<Reporter> {
        Arc::new(Reporter {
            queues: Mutex::new(Queues::default()),
            attributed_cap: attributed_cap.max(1),
            anonymous_cap: anonymous_cap.max(1),
            wake: Notify::new(),
            dropped: AtomicU64::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `event` on its queue (with a workload, or without), dropping that queue's oldest event first when full.
    /// Constant time, no await.
    pub fn push(&self, event: Event) {
        let mut q = self.lock();
        let (queue, cap, kind) = if event.workload.is_some() {
            (&mut q.attributed, self.attributed_cap, "attributed")
        } else {
            (&mut q.anonymous, self.anonymous_cap, "anonymous")
        };
        if queue.len() >= cap {
            if let Some(old) = queue.pop_front() {
                self.note_dropped(kind, u64::from(old.count));
            }
        }
        queue.push_back(event);
        drop(q);
        self.wake.notify_one();
    }

    fn note_dropped(&self, kind: &'static str, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
        crate::metrics::egress_events_dropped(kind, n);
    }

    /// Puts a batch that could not be delivered back at the FRONT of its queue (oldest first), then trims each queue to
    /// its cap from the front; only what no longer fits is dropped and counted.
    fn requeue(&self, batch: Vec<Event>) {
        let mut guard = self.lock();
        let q = &mut *guard;
        for ev in batch.into_iter().rev() {
            if ev.workload.is_some() {
                q.attributed.push_front(ev);
            } else {
                q.anonymous.push_front(ev);
            }
        }
        for (queue, cap, kind) in [
            (&mut q.attributed, self.attributed_cap, "attributed"),
            (&mut q.anonymous, self.anonymous_cap, "anonymous"),
        ] {
            while queue.len() > cap {
                if let Some(old) = queue.pop_front() {
                    self.note_dropped(kind, u64::from(old.count));
                }
            }
        }
    }

    /// Events dropped by this reporter (a full queue, or an overflow after a requeue), counting folded duplicates.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Queued event records (duplicates not yet folded count once each).
    pub fn len(&self) -> usize {
        let q = self.lock();
        q.attributed.len() + q.anonymous.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A copy of the queued events, attributed first, oldest first.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<Event> {
        let q = self.lock();
        q.attributed
            .iter()
            .chain(q.anonymous.iter())
            .cloned()
            .collect()
    }

    /// The next batch: attributed events first, then anonymous; at most [`MAX_BATCH`] distinct (entry, dest, reason,
    /// workload, principal, turn) events, identical ones folded into one with their `count` summed.
    fn take_batch(&self) -> Vec<Event> {
        let mut guard = self.lock();
        let q = &mut *guard;
        let mut out: Vec<Event> = Vec::new();
        let mut index: HashMap<DedupKey, usize> = HashMap::new();
        for queue in [&mut q.attributed, &mut q.anonymous] {
            while let Some(front) = queue.front() {
                let key = (
                    front.entry.clone(),
                    front.dest.clone(),
                    front.reason,
                    front.workload.clone(),
                    front.principal.clone(),
                    front.turn.clone(),
                );
                if let Some(&i) = index.get(&key) {
                    if let Some(ev) = queue.pop_front() {
                        out[i].count = out[i].count.saturating_add(ev.count);
                    }
                    continue;
                }
                if out.len() >= MAX_BATCH {
                    break;
                }
                if let Some(ev) = queue.pop_front() {
                    index.insert(key, out.len());
                    out.push(ev);
                }
            }
        }
        out
    }

    /// Delivers queued events through `sink` until `stop` resolves: waits for the first event, flushes it at once, then
    /// flushes again at most every [`FLUSH_INTERVAL`]. A batch the sink fails to deliver goes back to the front of its
    /// queue and the next attempt waits twice as long (200 ms doubling to [`MAX_BACKOFF`], with jitter), resetting on
    /// the first success: the coordinator being down costs a bounded amount of memory and a slow, quiet retry, never
    /// latency on a proxied request.
    pub async fn run<S: Sink>(self: Arc<Self>, sink: S, stop: impl Future<Output = ()>) {
        let work = async {
            let mut backoff = FLUSH_INTERVAL;
            loop {
                let batch = self.take_batch();
                if batch.is_empty() {
                    self.wake.notified().await;
                    continue;
                }
                match sink.send(batch.clone()).await {
                    Outcome::Delivered => {
                        backoff = FLUSH_INTERVAL;
                        tokio::time::sleep(FLUSH_INTERVAL).await;
                    }
                    Outcome::Reject(status) => {
                        // Retrying the same batch cannot succeed and would block newer events behind it: drop it. A 401 or 403
                        // suggests a keyring or version skew between broker and coordinator. No event contents are logged.
                        let n: u64 = batch.iter().map(|e| u64::from(e.count)).sum();
                        let level = if matches!(status, 401 | 403) {
                            "WARN "
                        } else {
                            ""
                        };
                        eprintln!(
                            "kubeclaw-broker: {level}egress events rejected by the coordinator (status {status}); dropped {} events ({n} attempts)",
                            batch.len()
                        );
                        self.note_dropped("rejected", n);
                        // Not a failure of the link: no backoff growth.
                        tokio::time::sleep(FLUSH_INTERVAL).await;
                    }
                    Outcome::Retry => {
                        self.requeue(batch);
                        tokio::time::sleep(backoff.mul_f64(0.5 + rand::random::<f64>() * 0.5))
                            .await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                }
            }
        };
        tokio::select! { () = work => {}, () = stop => {} }
    }
}

/// What became of one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The coordinator accepted it.
    Delivered,
    /// Not delivered, worth trying again later (network error, 5xx, 408, 429, a failed token mint).
    Retry,
    /// The coordinator refused it for good (any other 4xx, with its status): retrying the same batch cannot succeed.
    Reject(u16),
}

/// The outcome of an HTTP status: 2xx delivered; 408, 429 and 5xx retry; any other status (4xx, and the unexpected 1xx/3xx
/// with redirects off) is a rejection.
pub(crate) fn classify_status(status: u16) -> Outcome {
    match status {
        200..=299 => Outcome::Delivered,
        408 | 429 | 500..=599 => Outcome::Retry,
        s => Outcome::Reject(s),
    }
}

/// Where a batch goes.
pub trait Sink: Send + Sync + 'static {
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>>;
}

/// The production sink: `POST <url>` with `authorization: Bearer <egress-report token>`.
pub struct HttpSink {
    client: reqwest::Client,
    url: String,
    keyring: KeyRing,
    token: Mutex<Option<(String, Instant)>>,
}

impl HttpSink {
    pub fn new(url: String, keyring: KeyRing) -> anyhow::Result<HttpSink> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            // Never through an environment proxy: the coordinator is reached directly. The default URL is the plain-http
            // `kubeclaw-gateway` catalog entry, so there is no CA bundle to configure; an operator-set https URL uses
            // reqwest's built-in web PKI roots.
            .no_proxy()
            .build()?;
        Ok(HttpSink {
            client,
            url,
            keyring,
            token: Mutex::new(None),
        })
    }

    /// The cached token, re-minted once it is [`TOKEN_REUSE`] old.
    fn bearer(&self) -> anyhow::Result<String> {
        let mut slot = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, at)) = slot.as_ref() {
            if at.elapsed() < TOKEN_REUSE {
                return Ok(t.clone());
            }
        }
        let t = self.keyring.mint_egress_report()?;
        *slot = Some((t.clone(), Instant::now()));
        Ok(t)
    }
}

impl Sink for HttpSink {
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>> {
        Box::pin(async move {
            let Ok(token) = self.bearer() else {
                return Outcome::Retry;
            };
            let body = serde_json::json!({ "events": batch });
            match self
                .client
                .post(&self.url)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => classify_status(r.status().as_u16()),
                Err(_) => Outcome::Retry,
            }
        })
    }
}

static REPORTER: OnceLock<Arc<Reporter>> = OnceLock::new();

/// The process-wide reporter, when one was installed.
#[cfg(test)]
pub(crate) fn installed() -> Option<&'static Arc<Reporter>> {
    REPORTER.get()
}

/// Installs the process-wide reporter (once). Without one, [`report`] is a no-op and only the stderr line is written.
pub fn install(reporter: Arc<Reporter>) -> bool {
    REPORTER.set(reporter).is_ok()
}

/// `KUBECLAW_EGRESS_REPORT_URL`: unset derives `<scheme>://<host>:<port>/v1/egress-events` from the catalog's
/// `kubeclaw-gateway` entry (how the broker already reaches the coordinator's gateway listener); empty disables reporting.
pub fn resolve_url(env: Option<&str>, entries: &[CatalogEntry]) -> Option<String> {
    match env {
        Some("") => None,
        Some(u) => Some(u.to_string()),
        None => gateway_base(entries).map(|base| format!("{base}/v1/egress-events")),
    }
}

/// `<scheme>://<host>:<port>` of the catalog's `kubeclaw-gateway` entry: how the broker reaches the coordinator's gateway
/// listener. `None` when the catalog has no such entry or it is not a host entry.
pub(crate) fn gateway_base(entries: &[CatalogEntry]) -> Option<String> {
    entries
        .iter()
        .find(|e| e.id == kubeclaw_proto::GATEWAY_CATALOG_ID)
        .and_then(|e| match &e.destination {
            Destination::Host { host, port } => Some(format!("{}://{host}:{port}", e.scheme)),
            _ => None,
        })
}

/// Starts the reporter task when a URL resolves. Called once at broker startup.
pub fn start(
    env: Option<&str>,
    entries: &[CatalogEntry],
    keyring: &KeyRing,
) -> anyhow::Result<Option<String>> {
    let Some(url) = resolve_url(env, entries) else {
        return Ok(None);
    };
    let sink = HttpSink::new(url.clone(), keyring.clone())?;
    let reporter = Reporter::new(ATTRIBUTED_CAPACITY, ANONYMOUS_CAPACITY);
    if install(reporter.clone()) {
        tokio::spawn(reporter.run(sink, std::future::pending()));
    }
    Ok(Some(url))
}

/// RFC 3339 UTC, whole seconds.
pub(crate) fn rfc3339(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The reason of a failed upstream dial (`TcpStream::connect` then, for https, the TLS handshake): an OS-level error is the
/// dial itself, an error wrapping another (the rustls failure `tokio-rustls` boxes into an `io::Error`) is the handshake.
pub(crate) fn io_reason(e: &std::io::Error) -> Reason {
    if e.get_ref().is_some() {
        Reason::TlsFailed
    } else {
        Reason::DialFailed
    }
}

/// The reason of a failed reqwest exchange with an admitted upstream, read from the error's source chain: a failed name
/// lookup (the pinned resolver found nothing) is `dns_failed`; a connect
/// failure caused by TLS is `tls_failed`, any other connect failure `dial_failed`; everything else (a timeout, a protocol or
/// body error after connecting) is `upstream_error`.
pub(crate) fn send_error_reason(e: &reqwest::Error) -> Reason {
    if !e.is_connect() {
        return Reason::UpstreamError;
    }
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    let mut tls = false;
    while let Some(s) = src {
        let t = s.to_string().to_ascii_lowercase();
        if t.contains("dns error") || t.contains("failed to lookup") {
            return Reason::DnsFailed;
        }
        if [
            "certificate",
            "tls",
            "handshake",
            "invalid peer",
            "corrupt message",
            "alert",
        ]
        .iter()
        .any(|k| t.contains(k))
        {
            tls = true;
        }
        src = s.source();
    }
    if tls {
        Reason::TlsFailed
    } else {
        Reason::DialFailed
    }
}

/// Cuts a free-text identity field to 128 bytes on a character boundary, so one oversized `sub` or `tid` cannot make the
/// coordinator refuse a whole batch.
fn truncate_field(mut s: String) -> String {
    if s.len() > 128 {
        let mut end = 128;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn nonempty(s: &str) -> Option<String> {
    (!s.is_empty() && s != "-" && s != "anonymous").then(|| s.to_string())
}

/// Queues one denied or failed attempt for the coordinator. Skipped (stderr line only) when no reporter is installed or
/// `dest` is not a `host:port`. Never blocks.
pub(crate) fn report(entry: &str, dest: &str, reason: Reason, who: Who<'_>) {
    let Some(reporter) = REPORTER.get() else {
        return;
    };
    push_to(reporter, entry, dest, reason, who);
}

fn push_to(reporter: &Reporter, entry: &str, dest: &str, reason: Reason, who: Who<'_>) {
    if !is_host_port(dest) || entry.is_empty() || entry.len() > 128 || who.workload.len() > 128 {
        return;
    }
    reporter.push(Event {
        entry: entry.to_string(),
        dest: dest.to_string(),
        reason: reason.as_str(),
        workload: nonempty(who.workload),
        principal: nonempty(who.principal).map(truncate_field),
        turn: nonempty(who.turn).map(truncate_field),
        at: rfc3339(SystemTime::now()),
        count: 1,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    struct ChanSink(mpsc::UnboundedSender<Vec<Event>>);
    impl Sink for ChanSink {
        fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>> {
            Box::pin(async move {
                if self.0.send(batch).is_ok() {
                    Outcome::Delivered
                } else {
                    Outcome::Retry
                }
            })
        }
    }

    fn ev(n: usize) -> Event {
        Event {
            entry: "e".into(),
            dest: format!("h{n}.test:443"),
            reason: Reason::DenyList.as_str(),
            workload: Some("w".into()),
            principal: Some("p".into()),
            turn: None,
            at: rfc3339(SystemTime::now()),
            count: 1,
        }
    }

    fn anon(n: usize) -> Event {
        Event {
            workload: None,
            principal: None,
            ..ev(n)
        }
    }

    #[test]
    fn the_reporter_never_blocks_and_drops_oldest_when_full() {
        let r = Reporter::new(4, 4);
        // No consumer is running at all: pushing is a plain synchronous call that returns (this is a plain `#[test]`:
        // anything that awaited or blocked on a consumer could not complete).
        for i in 0..1000 {
            r.push(ev(i));
        }
        assert_eq!(r.len(), 4);
        assert_eq!(r.dropped(), 996);
        let kept: Vec<String> = r.take_batch().into_iter().map(|e| e.dest).collect();
        assert_eq!(
            kept,
            [
                "h996.test:443",
                "h997.test:443",
                "h998.test:443",
                "h999.test:443"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_reporter_flushes_within_200ms() {
        let r = Reporter::new(64, 64);
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(r.clone().run(ChanSink(tx), std::future::pending()));
        let start = tokio::time::Instant::now();
        r.push(ev(1));
        let first = rx.recv().await.unwrap();
        assert_eq!(first.len(), 1);
        assert!(
            start.elapsed() < Duration::from_millis(5),
            "the first event flushes at once: {:?}",
            start.elapsed()
        );
        for i in 2..=5 {
            r.push(ev(i));
        }
        let rest = rx.recv().await.unwrap();
        assert_eq!(rest.len(), 4, "later events travel as one batch");
        assert!(
            start.elapsed() <= Duration::from_millis(205),
            "within 200 ms of the first flush: {:?}",
            start.elapsed()
        );
    }

    /// A sink that fails `fail_first` times, recording when every attempt happened and what it carried.
    type Attempts = Arc<Mutex<Vec<(tokio::time::Instant, Vec<Event>)>>>;
    struct Flaky {
        fail_first: usize,
        failure: Outcome,
        attempts: Attempts,
    }
    impl Sink for Flaky {
        fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>> {
            let mut a = self.attempts.lock().unwrap();
            a.push((tokio::time::Instant::now(), batch));
            let out = if a.len() > self.fail_first {
                Outcome::Delivered
            } else {
                self.failure
            };
            Box::pin(async move { out })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_down_coordinator_backs_off_with_jitter_and_keeps_the_events() {
        let attempts = Attempts::default();
        let r = Reporter::new(64, 64);
        tokio::spawn(r.clone().run(
            Flaky {
                fail_first: usize::MAX,
                failure: Outcome::Retry,
                attempts: Arc::clone(&attempts),
            },
            std::future::pending(),
        ));
        for i in 0..10 {
            r.push(ev(i));
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        let a = attempts.lock().unwrap();
        // 200 ms doubling to 30 s: a handful of attempts in two minutes, never a tight loop.
        assert!((6..=16).contains(&a.len()), "{} attempts", a.len());
        let gaps: Vec<Duration> = a.windows(2).map(|w| w[1].0 - w[0].0).collect();
        assert!(
            gaps.windows(2).take(7).all(|g| g[1] >= g[0]),
            "gaps never shrink below the cap: {gaps:?}"
        );
        assert!(
            *gaps.last().unwrap() >= Duration::from_secs(15),
            "reaches the cap band: {gaps:?}"
        );
        assert!(gaps.iter().all(|g| *g <= MAX_BACKOFF), "{gaps:?}");
        // Every attempt carried the same 10 events: nothing was dropped, nothing lost.
        assert!(a.iter().all(|(_, b)| b.len() == 10));
        assert_eq!(r.len(), 10);
        assert_eq!(r.dropped(), 0);
    }

    #[test]
    fn statuses_classify_into_delivered_retry_and_reject() {
        for s in [200, 201, 204] {
            assert_eq!(classify_status(s), Outcome::Delivered, "{s}");
        }
        for s in [408, 429, 500, 502, 503, 504] {
            assert_eq!(classify_status(s), Outcome::Retry, "{s}");
        }
        for s in [400, 401, 403, 404, 413, 422, 302] {
            assert_eq!(classify_status(s), Outcome::Reject(s), "{s}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_batch_is_dropped_and_counted_and_newer_events_still_go_out() {
        let attempts = Attempts::default();
        let r = Reporter::new(64, 64);
        // The first send is refused for good (413); everything after is accepted.
        tokio::spawn(r.clone().run(
            Flaky {
                fail_first: 1,
                failure: Outcome::Reject(413),
                attempts: Arc::clone(&attempts),
            },
            std::future::pending(),
        ));
        for _ in 0..3 {
            r.push(ev(1));
        }
        r.push(ev(2));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(attempts.lock().unwrap().len(), 1, "one rejected attempt");
        assert_eq!(r.dropped(), 4, "dropped by attempt count (3 folded + 1)");
        assert!(r.is_empty(), "the rejected batch was not requeued");
        // A newer event is not stuck behind it, and there was no backoff: it goes out within the 200 ms flush interval.
        r.push(ev(3));
        tokio::time::sleep(Duration::from_millis(250)).await;
        let a = attempts.lock().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[1].1.len(), 1);
        assert_eq!(a[1].1[0].dest, "h3.test:443");
        assert_eq!(r.dropped(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_rejections_do_not_grow_the_backoff() {
        let attempts = Attempts::default();
        let r = Reporter::new(64, 64);
        tokio::spawn(r.clone().run(
            Flaky {
                fail_first: usize::MAX,
                failure: Outcome::Reject(400),
                attempts: Arc::clone(&attempts),
            },
            std::future::pending(),
        ));
        for i in 0..5 {
            r.push(ev(i));
            tokio::time::sleep(Duration::from_millis(210)).await;
        }
        assert_eq!(
            attempts.lock().unwrap().len(),
            5,
            "each event is tried once, at the flush interval"
        );
        assert!(r.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_batch_is_requeued_in_order_and_delivered_once_the_sink_recovers() {
        let attempts = Attempts::default();
        let r = Reporter::new(64, 64);
        tokio::spawn(r.clone().run(
            Flaky {
                fail_first: 2,
                failure: Outcome::Retry,
                attempts: Arc::clone(&attempts),
            },
            std::future::pending(),
        ));
        for i in 0..3 {
            r.push(ev(i));
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        {
            let a = attempts.lock().unwrap();
            assert_eq!(a.len(), 3, "two failures, then one success");
            let dests = |b: &Vec<Event>| b.iter().map(|e| e.dest.clone()).collect::<Vec<_>>();
            assert_eq!(
                dests(&a[2].1),
                ["h0.test:443", "h1.test:443", "h2.test:443"]
            );
        }
        assert!(r.is_empty());
        assert_eq!(r.dropped(), 0);
        // Backoff resets on success: the next event goes out at once.
        r.push(ev(9));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(attempts.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_requeue_that_overflows_drops_the_oldest_and_counts_it() {
        let r = Reporter::new(4, 4);
        for i in 0..4 {
            r.push(ev(i));
        }
        let taken = r.take_batch();
        assert_eq!(taken.len(), 4);
        r.push(ev(10));
        r.push(ev(11));
        r.requeue(taken);
        assert_eq!(r.len(), 4);
        assert_eq!(r.dropped(), 2);
        let kept: Vec<String> = r.snapshot().into_iter().map(|e| e.dest).collect();
        assert_eq!(
            kept,
            ["h2.test:443", "h3.test:443", "h10.test:443", "h11.test:443"]
        );
    }

    #[test]
    fn anonymous_events_cannot_evict_attributed_ones_and_drain_last() {
        let r = Reporter::new(4, 2);
        for i in 0..4 {
            r.push(ev(i));
        }
        for i in 100..1100 {
            r.push(anon(i));
        }
        assert_eq!(r.len(), 4 + 2, "anonymous is bounded by its own cap");
        assert_eq!(r.dropped(), 998);
        let batch = r.take_batch();
        let dests: Vec<&str> = batch.iter().map(|e| e.dest.as_str()).collect();
        assert_eq!(
            dests,
            [
                "h0.test:443",
                "h1.test:443",
                "h2.test:443",
                "h3.test:443",
                "h1098.test:443",
                "h1099.test:443"
            ],
            "attributed first, untouched by the flood"
        );
    }

    #[test]
    fn identical_events_in_a_flush_are_folded_into_one_with_a_count() {
        let r = Reporter::new(64, 64);
        for _ in 0..5 {
            r.push(ev(1));
        }
        r.push(ev(2));
        for _ in 0..3 {
            r.push(anon(1));
        }
        let batch = r.take_batch();
        let got: Vec<(&str, bool, u32)> = batch
            .iter()
            .map(|e| (e.dest.as_str(), e.workload.is_some(), e.count))
            .collect();
        assert_eq!(
            got,
            [
                ("h1.test:443", true, 5),
                ("h2.test:443", true, 1),
                ("h1.test:443", false, 3)
            ],
            "a different workload is a different event"
        );
        assert_eq!(serde_json::to_value(&batch[0]).unwrap()["count"], 5);
        assert!(r.is_empty());
    }

    #[test]
    fn events_differing_in_principal_or_turn_are_not_folded() {
        let r = Reporter::new(64, 64);
        let cap = |principal: &str, turn: &str| Event {
            workload: Some("capability:tool".into()),
            principal: Some(principal.into()),
            turn: Some(turn.into()),
            ..ev(1)
        };
        r.push(cap("alice", "t1"));
        r.push(cap("bob", "t1"));
        r.push(cap("alice", "t2"));
        r.push(cap("alice", "t1"));
        let batch = r.take_batch();
        let got: Vec<(&str, &str, u32)> = batch
            .iter()
            .map(|e| {
                (
                    e.principal.as_deref().unwrap(),
                    e.turn.as_deref().unwrap(),
                    e.count,
                )
            })
            .collect();
        assert_eq!(
            got,
            [("alice", "t1", 2), ("bob", "t1", 1), ("alice", "t2", 1)],
            "principal and turn are part of the fold key; identical events still fold"
        );
    }

    #[test]
    fn a_batch_holds_at_most_100_distinct_events() {
        let r = Reporter::new(1024, 8);
        for i in 0..250 {
            r.push(ev(i));
        }
        assert_eq!(r.take_batch().len(), 100);
        assert_eq!(r.len(), 150);
    }

    #[test]
    fn principal_and_turn_are_cut_to_128_bytes_and_ipv6_dests_are_bracketed() {
        let r = Reporter::new(8, 8);
        let long = "é".repeat(100);
        let who = Who {
            principal: &long,
            workload: "w",
            turn: &long,
            scope_root: "",
            note: None,
        };
        push_to(
            &r,
            "e",
            &host_port("2001:db8::1", 443),
            Reason::NotIpv4,
            who,
        );
        let e = &r.take_batch()[0];
        assert_eq!(e.dest, "[2001:db8::1]:443");
        assert_eq!(e.principal.as_ref().unwrap().len(), 128);
        assert_eq!(e.turn.as_ref().unwrap().len(), 128);
        assert_eq!(host_port("a.test", 80), "a.test:80");
        assert_eq!(host_port("[::1]", 80), "[::1]:80");
    }

    #[test]
    fn dest_must_be_host_port_only() {
        for ok in [
            "example.com:443",
            "10.0.0.1:5432",
            "a-b.c_d.test:1",
            "[::1]:80",
        ] {
            assert!(is_host_port(ok), "{ok}");
        }
        for bad in [
            "",
            "example.com",
            "example.com:",
            "example.com:99999",
            "a/b:80",
            "h:80/path",
            "h:80?q=1",
            "u@h:80",
            "h :80",
            "h\n:80",
            ":80",
            "-",
        ] {
            assert!(!is_host_port(bad), "{bad:?}");
        }
        assert!(!is_host_port(&format!("{}:80", "a".repeat(260))));
    }

    #[test]
    fn push_to_skips_an_invalid_dest_and_shapes_the_event() {
        let r = Reporter::new(8, 8);
        push_to(&r, "e", "verify", Reason::NotAdmitted, Who::ANON);
        assert!(r.is_empty());
        push_to(&r, "web", "a.test:443", Reason::NotAdmitted, Who::ANON);
        let claims = Claims {
            tsc: None,
            sub: "user:alice".into(),
            workload: "job-1".into(),
            creds: vec![],
            exp: 0,
            typ: "broker".into(),
            pri: String::new(),
            svc: vec![],
            svc_exp: 0,
            tid: "turn-9".into(),
            jid: String::new(),
        };
        push_to(&r, "web", "b.test:443", Reason::DenyList, Who::of(&claims));
        let evs = r.take_batch();
        let json = serde_json::to_value(&evs).unwrap();
        assert_eq!(json[1]["workload"], serde_json::Value::Null);
        assert_eq!(json[1]["principal"], serde_json::Value::Null);
        assert_eq!(json[1]["turn"], serde_json::Value::Null);
        assert_eq!(json[0]["reason"], "deny_list");
        assert_eq!(json[0]["workload"], "job-1");
        assert_eq!(json[0]["principal"], "user:alice");
        assert_eq!(json[0]["turn"], "turn-9");
        assert_eq!(json[0]["dest"], "b.test:443");
        assert_eq!(json[0]["entry"], "web");
        assert!(json[0]["at"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_781_000_000)),
            "2026-06-09T10:13:20Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
    }

    #[test]
    fn the_url_defaults_to_the_gateway_entry_and_empty_turns_it_off() {
        assert_eq!(resolve_url(Some(""), &[]), None);
        assert_eq!(
            resolve_url(Some("http://x:1/v1/egress-events"), &[]).as_deref(),
            Some("http://x:1/v1/egress-events")
        );
        assert_eq!(resolve_url(None, &[]), None);
    }

    /// V1: the table of every refusal/failure site helper and the reason it yields. Sites that build the reason inline
    /// (a literal `Some(Reason::X)` at the call) are listed by name; the audit lines they write are pinned by the
    /// connect/proxy/dynamic/websocket tests.
    #[tokio::test]
    async fn every_refusal_site_maps_to_a_reason() {
        use crate::connect::CheckError;
        use crate::public::PickError;
        use axum::http::HeaderMap;
        let addr: std::net::SocketAddr = "10.0.0.1:80".parse().unwrap();
        let ring = KeyRing::generate("k1");
        let valid = ring
            .mint(
                "w",
                "p",
                &[crate::catalog::CredentialId("other".into())],
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap();
        let refusal = |token: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(t) = token {
                h.insert(kubeclaw_proto::TOKEN_HEADER, t.parse().unwrap());
            }
            crate::proxy::verify_capability_token(&h, &ring, "entry")
                .unwrap_err()
                .reason
        };
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = refused.local_addr().unwrap();
        drop(refused);
        let connect_err = reqwest::Client::new()
            .get(format!("http://{dead}/"))
            .send()
            .await
            .unwrap_err();
        // An upstream that accepts and hangs up: connected fine, then no response (not a connect failure).
        let hangup = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hangup_addr = hangup.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = hangup.accept().await.unwrap();
            drop(sock);
        });
        let timeout_err = reqwest::Client::new()
            .get(format!("http://{hangup_addr}/"))
            .send()
            .await
            .unwrap_err();
        let dns_err = reqwest::Client::new()
            .get("http://no-such-host.invalid:80/")
            .send()
            .await
            .unwrap_err();
        let table: Vec<(&str, Reason)> = vec![
            (
                "connect: no token (tunnel and public)",
                Reason::NoCredential,
            ),
            ("token verifier: no token header", refusal(None)),
            (
                "token verifier: unverifiable token",
                refusal(Some("not.a.jwt")),
            ),
            (
                "token verifier: verified, names another entry",
                refusal(Some(&valid)),
            ),
            (
                "resolve_and_check: resolver failure",
                CheckError::Resolution("x".into()).reason(),
            ),
            (
                "resolve_and_check: deny-list hit",
                CheckError::Denied { addr }.reason(),
            ),
            (
                "resolve_and_check: not IPv4",
                CheckError::NotIpv4 { addr }.reason(),
            ),
            (
                "public connect: every address denied",
                PickError::Denied.reason(),
            ),
            (
                "public connect: only IPv6 answers",
                PickError::NotIpv4.reason(),
            ),
            (
                "upstream send: connection refused",
                crate::egress_report::send_error_reason(&connect_err),
            ),
            (
                "upstream send: hang-up after connect",
                crate::egress_report::send_error_reason(&timeout_err),
            ),
            (
                "upstream send: name does not resolve",
                crate::egress_report::send_error_reason(&dns_err),
            ),
            (
                "ws dial: OS connect error",
                io_reason(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
            ),
            (
                "ws dial: TLS handshake error",
                io_reason(&std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bad certificate",
                )),
            ),
            ("concurrency cap reached", Reason::CapReached),
            (
                "destination not admitted by the entry or token",
                Reason::NotAdmitted,
            ),
            // The job gate (`decision::job`) refuses with exactly these; its tests pin every status and text.
            ("job gate: the job has ended", Reason::JobEnded),
            ("job gate: the job is unknown", Reason::JobUnknown),
            ("job gate: no registry answer", Reason::RegistryUnavailable),
            ("job gate: another pod", Reason::PeerMismatch),
            ("job gate: pod not registered", Reason::PeerUnregistered),
        ];
        let expect = [
            Reason::NoCredential,
            Reason::NoCredential,
            Reason::InvalidToken,
            Reason::NotAdmitted,
            Reason::DnsFailed,
            Reason::DenyList,
            Reason::NotIpv4,
            Reason::DenyList,
            Reason::NotIpv4,
            Reason::DialFailed,
            Reason::UpstreamError,
            Reason::DnsFailed,
            Reason::DialFailed,
            Reason::TlsFailed,
            Reason::CapReached,
            Reason::NotAdmitted,
            Reason::JobEnded,
            Reason::JobUnknown,
            Reason::RegistryUnavailable,
            Reason::PeerMismatch,
            Reason::PeerUnregistered,
        ];
        for ((site, got), want) in table.iter().zip(expect) {
            assert_eq!(*got, want, "{site}");
        }
        // The closed set is exactly V1's, and every value but the two the table cannot reach through a helper is in it.
        let words: Vec<&str> = Reason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            words,
            [
                "not_admitted",
                "invalid_token",
                "no_credential",
                "deny_list",
                "dns_failed",
                "redirect_refused",
                "cap_reached",
                "dial_failed",
                "upstream_error",
                "tls_failed",
                "not_ipv4",
                "network_policy",
                "unsupported_position",
                "out_of_scope",
                "path_not_allowed",
                "job_ended",
                "job_unknown",
                "registry_unavailable",
                "peer_mismatch",
                "peer_unregistered"
            ]
        );
        assert_eq!(Reason::ALL.len(), 20);
        let covered: std::collections::HashSet<Reason> = table.iter().map(|(_, r)| *r).collect();
        for r in Reason::ALL {
            // `redirect_refused` is reserved: the broker returns a 3xx to the caller unfollowed and has no refusing site.
            // `network_policy` is the CNI reader's alone (see `the_broker_never_constructs_network_policy`).
            // `unsupported_position` is the Envoy adapter's alone: the Rust plane stamps every position.
            assert!(
                covered.contains(&r)
                    || r == Reason::RedirectRefused
                    || r == Reason::NetworkPolicy
                    || r == Reason::UnsupportedPosition
                    // The two scope reasons are written only by `decision::scope::refuse`.
                    || r == Reason::OutOfScope
                    || r == Reason::PathNotAllowed,
                "{r:?} has no site"
            );
        }
    }

    #[test]
    fn reason_all_has_twenty_values_and_each_word_is_snake_case() {
        assert_eq!(Reason::ALL.len(), 20);
        for r in Reason::ALL {
            let w = r.as_str();
            assert!(
                !w.is_empty()
                    && w.split('_').all(|p| !p.is_empty()
                        && p.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
                "{w}"
            );
        }
        assert_eq!(Reason::JobEnded.as_str(), "job_ended");
        assert_eq!(Reason::JobUnknown.as_str(), "job_unknown");
        assert_eq!(Reason::RegistryUnavailable.as_str(), "registry_unavailable");
        assert_eq!(Reason::PeerMismatch.as_str(), "peer_mismatch");
        assert_eq!(Reason::PeerUnregistered.as_str(), "peer_unregistered");
        assert_eq!(Reason::OutOfScope.as_str(), "out_of_scope");
        assert_eq!(Reason::PathNotAllowed.as_str(), "path_not_allowed");
        // Exhaustive on purpose: a new variant stops compiling until `ALL` and this table know it.
        let index = |r: Reason| match r {
            Reason::NotAdmitted => 0,
            Reason::InvalidToken => 1,
            Reason::NoCredential => 2,
            Reason::DenyList => 3,
            Reason::DnsFailed => 4,
            Reason::RedirectRefused => 5,
            Reason::CapReached => 6,
            Reason::DialFailed => 7,
            Reason::UpstreamError => 8,
            Reason::TlsFailed => 9,
            Reason::NotIpv4 => 10,
            Reason::NetworkPolicy => 11,
            Reason::UnsupportedPosition => 12,
            Reason::OutOfScope => 13,
            Reason::PathNotAllowed => 14,
            Reason::JobEnded => 15,
            Reason::JobUnknown => 16,
            Reason::RegistryUnavailable => 17,
            Reason::PeerMismatch => 18,
            Reason::PeerUnregistered => 19,
        };
        let indexes: Vec<usize> = Reason::ALL.iter().map(|r| index(*r)).collect();
        assert_eq!(indexes, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn actor_and_who_carry_the_scope_root() {
        const ROOT: &str = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";
        let scope = crate::scope::TargetScope::parse(
            &serde_json::json!({"targets": [{"host": "a.example.com"}]}),
        )
        .unwrap();
        let mut c = Claims {
            sub: "s".into(),
            workload: "w".into(),
            creds: vec![],
            exp: 0,
            typ: "broker".into(),
            pri: String::new(),
            svc: vec![],
            svc_exp: 0,
            tid: String::new(),
            tsc: None,
            jid: String::new(),
        };
        assert_eq!(Who::of(&c).scope_root, "");
        assert_eq!(Actor::of(&c).scope_root, "");
        c.tsc = Some(crate::token::TaskScopeClaim {
            root: ROOT.into(),
            scope,
        });
        assert_eq!(Who::of(&c).scope_root, ROOT);
        let actor = Actor::of(&c);
        assert_eq!(actor.scope_root, ROOT);
        assert_eq!(Who::of_actor(&actor).scope_root, ROOT);
        assert_eq!(Actor::who(&Some(actor)).scope_root, ROOT);
        assert_eq!(Who::ANON.scope_root, "");
        assert_eq!(Who::named("p").scope_root, "");
        assert!(Who::named("p").note.is_none());
    }

    #[test]
    fn scope_suffix_is_empty_unscoped_and_ends_with_the_root_and_the_note() {
        const ROOT: &str = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";
        assert_eq!(Who::named("p").scope_suffix(), "");
        let mut who = Who::named("p");
        who.scope_root = ROOT;
        assert_eq!(who.scope_suffix(), format!(" scope_root={ROOT}"));
        let note = RefusalNote {
            layer: "scope",
            method: "GE T=".into(),
            rule: "deny:2".into(),
        };
        who.note = Some(&note);
        assert_eq!(
            who.scope_suffix(),
            format!(" scope_root={ROOT} layer=scope method=GE\\ T\\= rule=deny:2")
        );
        // A catalog-layer note on an unscoped token still reports layer, method and rule.
        let catalog = RefusalNote {
            layer: "catalog",
            method: "GET".into(),
            rule: "allow-miss".into(),
        };
        let mut unscoped = Who::named("p");
        unscoped.note = Some(&catalog);
        assert_eq!(
            unscoped.scope_suffix(),
            " layer=catalog method=GET rule=allow-miss"
        );
    }

    /// E3: `network_policy` belongs to the CNI flow reader. No broker source file names the variant in production code outside the enum's own two arms (`ALL` and `as_str`).
    #[test]
    fn the_broker_never_constructs_network_policy() {
        let needle = format!("{}::{}", "Reason", "NetworkPolicy");
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            // Production code only: everything before the file's test module.
            let text = std::fs::read_to_string(&path).unwrap();
            let n = text
                .split("#[cfg(test)]")
                .next()
                .unwrap()
                .matches(&needle)
                .count();
            let allowed = if path.ends_with("egress_report.rs") {
                2
            } else {
                0
            };
            assert_eq!(n, allowed, "{} names {needle}", path.display());
            seen += 1;
        }
        assert!(seen > 5, "the scan found the broker sources");
        assert_eq!(Reason::NetworkPolicy.as_str(), "network_policy");
    }

    /// The wire contract Task 2's route receives: bearer token, JSON body, shape of an event.
    #[tokio::test]
    async fn the_http_sink_posts_the_batch_with_an_egress_report_bearer() {
        type Seen = Arc<Mutex<Vec<(Option<String>, serde_json::Value)>>>;
        use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
        let seen: Seen = Arc::default();
        async fn handler(
            State(seen): State<Seen>,
            h: HeaderMap,
            Json(b): Json<serde_json::Value>,
        ) -> &'static str {
            let auth = h
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            seen.lock().unwrap().push((auth, b));
            "ok"
        }
        let app = Router::new()
            .route("/v1/egress-events", post(handler))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ring = KeyRing::generate("k1");
        let sink = HttpSink::new(
            format!("http://127.0.0.1:{port}/v1/egress-events"),
            ring.clone(),
        )
        .unwrap();
        assert_eq!(sink.send(vec![ev(1)]).await, Outcome::Delivered);
        assert_eq!(sink.send(vec![ev(2)]).await, Outcome::Delivered);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let bearer = |i: usize| {
            seen[i]
                .0
                .clone()
                .unwrap()
                .strip_prefix("Bearer ")
                .unwrap()
                .to_string()
        };
        let claims = crate::token::EgressReportVerify::verify_egress_report(
            &ring.verifying_only(),
            &bearer(0),
        )
        .unwrap();
        assert_eq!(
            (claims.typ.as_str(), claims.aud.as_str()),
            ("egress-report", "coordinator")
        );
        assert_eq!(bearer(0), bearer(1), "one token is reused within 60 s");
        let e = &seen[0].1["events"][0];
        let mut keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "at",
                "count",
                "dest",
                "entry",
                "principal",
                "reason",
                "turn",
                "workload"
            ]
        );
        assert_eq!(e["dest"], "h1.test:443");
    }
}

//! Egress visibility, cycle E1 (docs/specs/2026-12-09-v2-egress-visibility.md, V1/V2/V3).
//!
//! * [`Reason`]: the one closed set of reasons for every broker refusal or failure site (V1).
//! * [`Who`]: the token identity every audit line carries (`principal=`, `workload=`, and `turn=` where known).
//! * [`Reporter`]: a bounded, asynchronous queue of denied/failed attempts, flushed to the coordinator gateway as
//!   `POST /v1/egress-events` batches (V2). It never delays a proxied request: [`report`] takes a short in-memory lock and
//!   returns; delivery runs on its own task, drops the OLDEST event when the queue is full and counts every drop in
//!   `kubeclaw_broker_egress_events_dropped_total`.
//!
//! The wire shape is `{"events":[{"entry","dest","reason","workload","principal","turn","at"}]}`; `dest` is `host:port` or
//! `ip:port` and nothing else (never a path or query), `workload`, `principal` and `turn` are `null` when the attempt had no
//! (verified) token or the token carried none, `at` is RFC 3339 UTC. The bearer is an `egress-report` token minted from the
//! broker's own keyring, at most every 60 s (`token::EGRESS_REPORT_TTL_SECS` = 120 s).

use std::collections::VecDeque;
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
}

impl Reason {
    /// Every value, for the tests.
    pub const ALL: [Reason; 11] = [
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
        }
    }
}

/// The reason word of an audit line: the enum value, or `-` for an allowed request.
pub(crate) fn reason_word(reason: Option<Reason>) -> &'static str {
    reason.map_or("-", Reason::as_str)
}

/// Who an audit line is about, borrowed from a verified token or the anonymous placeholders. An empty `turn` is none.
#[derive(Debug, Clone, Copy)]
pub struct Who<'a> {
    pub principal: &'a str,
    pub workload: &'a str,
    pub turn: &'a str,
}

impl<'a> Who<'a> {
    /// No (verified) token: nothing to attribute.
    pub const ANON: Who<'static> = Who {
        principal: "anonymous",
        workload: "-",
        turn: "",
    };

    pub fn of(c: &'a Claims) -> Who<'a> {
        Who {
            principal: &c.sub,
            workload: &c.workload,
            turn: &c.tid,
        }
    }

    /// A principal with no workload or turn (tests, and callers that only know the subject).
    pub fn named(principal: &'a str) -> Who<'a> {
        Who {
            principal,
            workload: "-",
            turn: "",
        }
    }

    pub fn of_actor(a: &'a Actor) -> Who<'a> {
        Who {
            principal: &a.principal,
            workload: &a.workload,
            turn: &a.turn,
        }
    }
}

/// The owned form of [`Who`], for handlers that carry the identity across awaits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Actor {
    pub principal: String,
    pub workload: String,
    pub turn: String,
}

impl Actor {
    pub fn of(c: &Claims) -> Actor {
        Actor {
            principal: c.sub.clone(),
            workload: c.workload.clone(),
            turn: c.tid.clone(),
        }
    }

    /// `None` is anonymous.
    pub fn who(actor: &Option<Actor>) -> Who<'_> {
        actor.as_ref().map_or(Who::ANON, Who::of_actor)
    }
}

/// One denied or failed attempt, as posted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub entry: String,
    pub dest: String,
    pub reason: &'static str,
    pub workload: Option<String>,
    pub principal: Option<String>,
    pub turn: Option<String>,
    pub at: String,
}

/// Most events one POST carries (spec V4: at most 100 items per batch).
pub const MAX_BATCH: usize = 100;
/// Events held in memory before the oldest are dropped.
pub const QUEUE_CAPACITY: usize = 1024;
/// After a flush, the next one waits this long (spec V2: the first event flushes at once, then at most every 200 ms).
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// A minted `egress-report` token is reused for this long (spec V3: minted at most every 60 s).
pub const TOKEN_REUSE: Duration = Duration::from_secs(60);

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

/// The bounded queue. `push` never blocks and never awaits.
pub struct Reporter {
    queue: Mutex<VecDeque<Event>>,
    capacity: usize,
    wake: Notify,
    dropped: AtomicU64,
}

impl Reporter {
    pub fn new(capacity: usize) -> Arc<Reporter> {
        Arc::new(Reporter {
            queue: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            wake: Notify::new(),
            dropped: AtomicU64::new(0),
        })
    }

    /// Queues `event`, dropping the oldest queued event first when full. Constant time, no await.
    pub fn push(&self, event: Event) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= self.capacity {
            q.pop_front();
            self.note_dropped(1);
        }
        q.push_back(event);
        drop(q);
        self.wake.notify_one();
    }

    fn note_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
        crate::metrics::egress_events_dropped(n);
    }

    /// Events dropped by this reporter (full queue or a failed delivery).
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A copy of the queued events, oldest first.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<Event> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn take_batch(&self) -> Vec<Event> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let n = q.len().min(MAX_BATCH);
        q.drain(..n).collect()
    }

    /// Delivers queued events through `sink` until `stop` resolves: waits for the first event, flushes it at once, then
    /// flushes again at most every [`FLUSH_INTERVAL`]. A batch the sink fails to deliver is dropped and counted (the
    /// coordinator being down must never grow memory or add latency).
    pub async fn run<S: Sink>(self: Arc<Self>, sink: S, stop: impl Future<Output = ()>) {
        let work = async {
            loop {
                let batch = self.take_batch();
                if batch.is_empty() {
                    self.wake.notified().await;
                    continue;
                }
                let n = batch.len() as u64;
                if !sink.send(batch).await {
                    self.note_dropped(n);
                }
                tokio::time::sleep(FLUSH_INTERVAL).await;
            }
        };
        tokio::select! { () = work => {}, () = stop => {} }
    }
}

/// Where a batch goes. `true` is delivered.
pub trait Sink: Send + Sync + 'static {
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;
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
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Ok(token) = self.bearer() else {
                return false;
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
                Ok(r) => r.status().is_success(),
                Err(_) => false,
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
        None => entries
            .iter()
            .find(|e| e.id == kubeclaw_proto::GATEWAY_CATALOG_ID)
            .and_then(|e| match &e.destination {
                Destination::Host { host, port } => {
                    Some(format!("{}://{host}:{port}/v1/egress-events", e.scheme))
                }
                _ => None,
            }),
    }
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
    let reporter = Reporter::new(QUEUE_CAPACITY);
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

/// The reason of a failed reqwest exchange with an admitted upstream: a connect failure caused by TLS is `tls_failed`, any
/// other connect failure is `dial_failed`, everything else (timeout, protocol error, body error) `upstream_error`.
pub(crate) fn send_error_reason(e: &reqwest::Error) -> Reason {
    if !e.is_connect() {
        return Reason::UpstreamError;
    }
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        let t = s.to_string().to_ascii_lowercase();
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
            return Reason::TlsFailed;
        }
        src = s.source();
    }
    Reason::DialFailed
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
        principal: nonempty(who.principal),
        turn: nonempty(who.turn),
        at: rfc3339(SystemTime::now()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    struct ChanSink(mpsc::UnboundedSender<Vec<Event>>);
    impl Sink for ChanSink {
        fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            Box::pin(async move { self.0.send(batch).is_ok() })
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
        }
    }

    #[test]
    fn the_reporter_never_blocks_and_drops_oldest_when_full() {
        let r = Reporter::new(4);
        // No consumer is running at all: pushing must still return at once.
        let t = Instant::now();
        for i in 0..1000 {
            r.push(ev(i));
        }
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "push blocked: {:?}",
            t.elapsed()
        );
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
        let r = Reporter::new(64);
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

    #[tokio::test(start_paused = true)]
    async fn a_failing_sink_drops_and_counts_but_never_grows_the_queue() {
        struct Down;
        impl Sink for Down {
            fn send(&self, _: Vec<Event>) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
                Box::pin(async { false })
            }
        }
        let r = Reporter::new(64);
        tokio::spawn(r.clone().run(Down, std::future::pending()));
        for i in 0..10 {
            r.push(ev(i));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(r.is_empty());
        assert_eq!(r.dropped(), 10);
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
        let r = Reporter::new(8);
        push_to(&r, "e", "verify", Reason::NotAdmitted, Who::ANON);
        assert!(r.is_empty());
        push_to(&r, "web", "a.test:443", Reason::NotAdmitted, Who::ANON);
        let claims = Claims {
            sub: "user:alice".into(),
            workload: "job-1".into(),
            creds: vec![],
            exp: 0,
            typ: "broker".into(),
            pri: String::new(),
            svc: vec![],
            svc_exp: 0,
            tid: "turn-9".into(),
        };
        push_to(&r, "web", "b.test:443", Reason::DenyList, Who::of(&claims));
        let evs = r.take_batch();
        let json = serde_json::to_value(&evs).unwrap();
        assert_eq!(json[0]["workload"], serde_json::Value::Null);
        assert_eq!(json[0]["principal"], serde_json::Value::Null);
        assert_eq!(json[0]["turn"], serde_json::Value::Null);
        assert_eq!(json[1]["reason"], "deny_list");
        assert_eq!(json[1]["workload"], "job-1");
        assert_eq!(json[1]["principal"], "user:alice");
        assert_eq!(json[1]["turn"], "turn-9");
        assert_eq!(json[1]["dest"], "b.test:443");
        assert_eq!(json[1]["entry"], "web");
        assert!(json[1]["at"].as_str().unwrap().ends_with('Z'));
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
            Reason::DialFailed,
            Reason::TlsFailed,
            Reason::CapReached,
            Reason::NotAdmitted,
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
                "not_ipv4"
            ]
        );
        let covered: std::collections::HashSet<Reason> = table.iter().map(|(_, r)| *r).collect();
        for r in Reason::ALL {
            // `redirect_refused` is reserved: the broker returns a 3xx to the caller unfollowed and has no refusing site.
            assert!(
                covered.contains(&r) || r == Reason::RedirectRefused,
                "{r:?} has no site"
            );
        }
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
        assert!(sink.send(vec![ev(1)]).await);
        assert!(sink.send(vec![ev(2)]).await);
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

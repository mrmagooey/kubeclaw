//! The report to `POST /v1/egress-events` on the coordinator's gateway listener (9003), with the reader's projected
//! ServiceAccount token as the bearer (docs/specs/2026-12-09-v2-egress-visibility.md V13).
//!
//! The wire shape is the broker reporter's (`kubeclaw_broker::egress_report`): `{"events":[{"entry","dest","reason","workload",
//! "at","count"}]}`, at most [`MAX_BATCH`] events, plus the top-level `"source":"cni"` that tells the route which identity and
//! which reason to expect. A CNI event has `entry` `cni`, `dest` `<ip>:<port>` (an IPv6 address bracketed), reason
//! `network_policy` and no principal or turn (a flow knows neither; the coordinator scopes by `workload`).
//!
//! Delivery mirrors the broker's: 2xx delivered; 408, 429, 5xx and network errors are retried with a doubling backoff from
//! 200 ms to 30 s with jitter; any other status drops the batch (retrying it cannot succeed).

use crate::metrics::Metrics;
use serde::Serialize;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;

/// Events per request (the route's cap).
pub const MAX_BATCH: usize = 100;
/// `entry` of every CNI event.
pub const ENTRY: &str = "cni";
/// The top-level `source` of every request.
pub const SOURCE: &str = "cni";
/// The reason of every CNI event (shared enum: `kubeclaw_broker::egress_report::Reason::NetworkPolicy`).
pub const REASON: &str = "network_policy";
pub const FIRST_BACKOFF: Duration = Duration::from_millis(200);
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A batch that keeps failing is logged on its first failure and then every this many attempts.
const RETRY_LOG_EVERY: u32 = 10;

/// One event as posted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub entry: &'static str,
    pub dest: String,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    pub at: String,
    pub count: u32,
}

impl Event {
    pub fn new(dest: String, workload: Option<String>, at: SystemTime, count: u32) -> Event {
        Event {
            entry: ENTRY,
            dest,
            reason: REASON,
            workload,
            at: rfc3339(at),
            count: count.max(1),
        }
    }
}

/// RFC 3339 UTC, whole seconds (the broker's format).
/// A time outside chrono's range (or before the epoch) is reported as now: it never panics.
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok());
    let dt = secs
        .and_then(|s| chrono::DateTime::<chrono::Utc>::from_timestamp(s, 0))
        .unwrap_or_else(chrono::Utc::now);
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The request body for `events`.
pub fn body(events: &[Event]) -> serde_json::Value {
    serde_json::json!({ "source": SOURCE, "events": events })
}

/// What became of one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    /// Not delivered, worth trying again (network error, 5xx, 408, 429, no token yet).
    Retry,
    /// Refused for good (any other 4xx, with its status).
    Reject(u16),
}

/// 2xx delivered; 408, 429 and 5xx retry; anything else is a rejection (as `kubeclaw_broker::egress_report::classify_status`).
pub fn classify_status(status: u16) -> Outcome {
    match status {
        200..=299 => Outcome::Delivered,
        408 | 429 | 500..=599 => Outcome::Retry,
        s => Outcome::Reject(s),
    }
}

/// The wait before retry number `attempt` (0 is the first): [`FIRST_BACKOFF`] doubling to [`MAX_BACKOFF`], jittered to 50-100 %.
pub fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = FIRST_BACKOFF
        .saturating_mul(1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX))
        .min(MAX_BACKOFF);
    base.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

/// Where a batch goes.
pub trait Sink: Send + Sync {
    fn send<'a>(&'a self, batch: &'a [Event])
        -> Pin<Box<dyn Future<Output = Outcome> + Send + 'a>>;
}

/// The production sink: `POST <url>` with `authorization: Bearer <token file contents>`. The projected token rotates, so the file is
/// read on every send.
pub struct HttpSink {
    client: reqwest::Client,
    url: String,
    token_path: PathBuf,
}

impl HttpSink {
    pub fn new(url: String, token_path: PathBuf) -> anyhow::Result<HttpSink> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            // The coordinator is reached directly, never through an environment proxy.
            .no_proxy()
            .build()?;
        Ok(HttpSink {
            client,
            url,
            token_path,
        })
    }
}

impl Sink for HttpSink {
    fn send<'a>(
        &'a self,
        batch: &'a [Event],
    ) -> Pin<Box<dyn Future<Output = Outcome> + Send + 'a>> {
        Box::pin(async move {
            let token = match tokio::fs::read_to_string(&self.token_path).await {
                Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
                _ => return Outcome::Retry,
            };
            match self
                .client
                .post(&self.url)
                .bearer_auth(token)
                .json(&body(batch))
                .send()
                .await
            {
                Ok(r) => classify_status(r.status().as_u16()),
                Err(_) => Outcome::Retry,
            }
        })
    }
}

/// Takes events from `rx` and delivers them in batches of at most [`MAX_BATCH`] until `stop` resolves. A batch that must be
/// retried is retried (alone, with backoff) until it is delivered or rejected; meanwhile `rx` fills and its sender drops the
/// overflow, so memory stays bounded.
pub async fn run(
    mut rx: mpsc::Receiver<Event>,
    sink: impl Sink,
    metrics: &Metrics,
    stop: impl Future<Output = ()>,
) {
    tokio::pin!(stop);
    loop {
        let mut batch = Vec::with_capacity(MAX_BATCH);
        tokio::select! {
            () = &mut stop => return,
            n = rx.recv_many(&mut batch, MAX_BATCH) => if n == 0 { return },
        }
        let mut attempt = 0u32;
        loop {
            match sink.send(&batch).await {
                Outcome::Delivered => {
                    metrics.posted(batch.len() as u64);
                    break;
                }
                Outcome::Reject(status) => {
                    eprintln!("kubeclaw-flow-reader: the coordinator refused {} event(s) with {status}; dropped", batch.len());
                    metrics.dropped("rejected", batch.len() as u64);
                    break;
                }
                Outcome::Retry => {
                    if attempt.is_multiple_of(RETRY_LOG_EVERY) {
                        eprintln!(
                            "kubeclaw-flow-reader: delivering {} event(s) failed (attempt {}); retrying with backoff",
                            batch.len(),
                            attempt + 1
                        );
                    }
                    let wait = backoff(attempt, rand::random::<f64>());
                    attempt = attempt.saturating_add(1);
                    tokio::select! { () = &mut stop => return, () = tokio::time::sleep(wait) => {} }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::UNIX_EPOCH;
    use tokio::time::Instant;

    fn ev(dest: &str, workload: Option<&str>, count: u32) -> Event {
        Event::new(
            dest.into(),
            workload.map(Into::into),
            UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            count,
        )
    }

    #[test]
    fn post_body_matches_the_e1_route_schema() {
        let id = "6f2c1d9e-3b1a-4c55-9a52-0d1e2f3a4b5c";
        let b = body(&[
            ev("10.96.0.12:9003", Some(id), 3),
            ev("[fd00::5]:443", None, 1),
        ]);
        assert_eq!(
            b,
            serde_json::json!({
                "source": "cni",
                "events": [
                    {"entry": "cni", "dest": "10.96.0.12:9003", "reason": "network_policy", "workload": id,
                     "at": "2027-01-15T08:00:00Z", "count": 3},
                    {"entry": "cni", "dest": "[fd00::5]:443", "reason": "network_policy",
                     "at": "2027-01-15T08:00:00Z", "count": 1},
                ],
            })
        );
        // Every event key is one the route's `RawEvent` knows (crates/coordinator/src/gateway/egress_events.rs), the required ones
        // are all present, and the caps hold.
        let known = [
            "entry",
            "dest",
            "reason",
            "workload",
            "principal",
            "turn",
            "at",
            "count",
        ];
        for e in b["events"].as_array().unwrap() {
            for k in e.as_object().unwrap().keys() {
                assert!(known.contains(&k.as_str()), "unknown key {k}");
            }
            for k in ["entry", "dest", "reason", "at"] {
                assert!(
                    e[k].as_str()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 255),
                    "{k}"
                );
            }
        }
        // A count of zero is never sent.
        assert_eq!(ev("1.1.1.1:1", None, 0).count, 1);
    }

    #[test]
    fn rfc3339_never_panics_on_out_of_range_times() {
        let far = std::time::UNIX_EPOCH + Duration::from_secs(u64::MAX / 2);
        assert!(rfc3339(far).ends_with('Z'));
        assert!(rfc3339(std::time::UNIX_EPOCH - Duration::from_secs(5)).ends_with('Z'));
    }

    #[test]
    fn statuses_classify_like_the_brokers() {
        for s in [200, 202, 299] {
            assert_eq!(classify_status(s), Outcome::Delivered);
        }
        for s in [408, 429, 500, 502, 503, 599] {
            assert_eq!(classify_status(s), Outcome::Retry, "{s}");
        }
        for s in [301, 400, 401, 403, 404, 413] {
            assert_eq!(classify_status(s), Outcome::Reject(s), "{s}");
        }
        assert_eq!(backoff(0, 1.0), FIRST_BACKOFF);
        assert_eq!(backoff(30, 1.0), MAX_BACKOFF);
        assert_eq!(backoff(1, 0.0), Duration::from_millis(200));
    }

    struct Scripted {
        statuses: Mutex<Vec<u16>>,
        calls: Arc<Mutex<Vec<(Instant, usize)>>>,
    }

    impl Sink for Scripted {
        fn send<'a>(
            &'a self,
            batch: &'a [Event],
        ) -> Pin<Box<dyn Future<Output = Outcome> + Send + 'a>> {
            self.calls
                .lock()
                .unwrap()
                .push((Instant::now(), batch.len()));
            let s = self.statuses.lock().unwrap().remove(0);
            Box::pin(async move { classify_status(s) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn post_retries_5xx_408_429_with_backoff_and_drops_other_4xx() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let sink = Scripted {
            statuses: Mutex::new(vec![503, 429, 408, 200, 403, 200]),
            calls: calls.clone(),
        };
        let metrics = Metrics::new();
        let (tx, rx) = mpsc::channel(16);
        tx.send(ev("1.1.1.1:1", None, 1)).await.unwrap();
        tx.send(ev("1.1.1.2:1", None, 2)).await.unwrap();
        let t0 = Instant::now();
        let driver = async {
            // First batch (2 events): 503, 429, 408 retried, then delivered.
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(metrics.posted_value(), 2);
            // Second batch: a 403 is dropped and never retried.
            tx.send(ev("1.1.1.3:1", None, 1)).await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(metrics.dropped_value("rejected"), 1);
            // Third: delivered at the first try.
            tx.send(ev("1.1.1.4:1", None, 1)).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        tokio::select! {
            () = run(rx, sink, &metrics, std::future::pending()) => panic!("the poster ended"),
            () = driver => {}
        }
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            6,
            "no retry after the 403 and none after a delivery"
        );
        assert_eq!(
            calls[0],
            (t0, 2),
            "both queued events went in one batch, at once"
        );
        for i in 1..4 {
            let gap = calls[i].0 - calls[i - 1].0;
            let max = backoff(i as u32 - 1, 1.0);
            assert!(
                gap >= max / 2 && gap <= max,
                "retry {i} waited {gap:?}, expected within [{:?}, {max:?}]",
                max / 2
            );
        }
        assert_eq!(metrics.posted_value(), 3);
    }

    #[tokio::test]
    async fn the_http_sink_posts_the_body_with_the_bearer_token() {
        use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
        type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;
        let seen: Seen = Arc::default();
        async fn h(
            State(s): State<Seen>,
            headers: HeaderMap,
            Json(b): Json<serde_json::Value>,
        ) -> &'static str {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            s.lock().unwrap().push((auth, b));
            "{}"
        }
        let app = Router::new()
            .route("/v1/egress-events", post(h))
            .with_state(seen.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        let sink = HttpSink::new(format!("http://{addr}/v1/egress-events"), token.clone()).unwrap();
        let batch = [ev("10.0.0.1:80", None, 1)];
        // No token file yet (the projected volume is not mounted): retry, nothing sent.
        assert_eq!(sink.send(&batch).await, Outcome::Retry);
        std::fs::write(&token, "tok.en\n").unwrap();
        assert_eq!(sink.send(&batch).await, Outcome::Delivered);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "Bearer tok.en");
        assert_eq!(seen[0].1, body(&batch));
        // A dead endpoint is a retry, not a rejection.
        let dead = HttpSink::new("http://127.0.0.1:1/v1/egress-events".into(), token).unwrap();
        assert_eq!(dead.send(&batch).await, Outcome::Retry);
    }
}

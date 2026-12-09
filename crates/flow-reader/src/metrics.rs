//! Prometheus families (opt-in `KUBECLAW_FLOW_READER_METRICS_BIND`, like the broker's). Labels are fixed words only; never a pod,
//! destination, namespace or workload.
//!
//! * `kubeclaw_flow_reader_connected`: 1 from a successful dial until the stream ends, else 0.
//! * `kubeclaw_flow_reader_flows_total{kind}`: flows read, by what became of them (`selected` or the [`crate::select::Ignore`] word).
//! * `kubeclaw_flow_reader_events_posted_total`: events the coordinator accepted.
//! * `kubeclaw_flow_reader_events_dropped_total{kind}`: events never delivered: `cap` (over the per-node window cap), `window_full`
//!   (the aggregation map was full), `queue` (the post queue was full), `rejected` (the coordinator refused them for good, a 4xx
//!   other than 408 and 429), `lost` (Hubble reported lost events).

use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use kubeclaw_metrics::{Counter, CounterVec, Gauge};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

pub struct Metrics {
    connected: Gauge,
    /// Every `connected` call, in order (tests assert transitions, not polled snapshots).
    #[cfg(test)]
    pub(crate) history: Mutex<Vec<bool>>,
    flows: CounterVec,
    posted: Counter,
    dropped: CounterVec,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub const fn new() -> Self {
        Metrics {
            #[cfg(test)]
            history: Mutex::new(Vec::new()),
            connected: Gauge::new(
                "kubeclaw_flow_reader_connected",
                "1 from a successful dial until the stream ends.",
            ),
            flows: CounterVec::new(
                "kubeclaw_flow_reader_flows_total",
                "Hubble flows read, by what became of them.",
                &["kind"],
            ),
            posted: Counter::new(
                "kubeclaw_flow_reader_events_posted_total",
                "Egress events the coordinator accepted.",
            ),
            dropped: CounterVec::new(
                "kubeclaw_flow_reader_events_dropped_total",
                "Egress events that were never delivered, by reason.",
                &["kind"],
            ),
        }
    }

    pub fn connected(&self, up: bool) {
        #[cfg(test)]
        self.history.lock().unwrap().push(up);
        self.connected.set(if up { 1.0 } else { 0.0 });
    }

    pub fn connected_value(&self) -> f64 {
        self.connected.get()
    }

    pub fn flow(&self, kind: &str) {
        self.flows.inc(&[kind]);
    }

    pub fn flows_value(&self, kind: &str) -> u64 {
        self.flows.with(&[kind]).get()
    }

    pub fn posted(&self, n: u64) {
        self.posted.add(n);
    }

    pub fn posted_value(&self) -> u64 {
        self.posted.get()
    }

    pub fn dropped(&self, kind: &str, n: u64) {
        self.dropped.add(&[kind], n);
    }

    pub fn dropped_value(&self, kind: &str) -> u64 {
        self.dropped.with(&[kind]).get()
    }

    /// Hubble reported `n` events lost (its ring buffer overflowed): they are drops of ours too.
    pub fn lost(&self, n: u64) {
        self.dropped("lost", n);
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        self.connected.render(&mut out);
        self.flows.render(&mut out);
        self.posted.render(&mut out);
        self.dropped.render(&mut out);
        out
    }
}

/// `GET /metrics` only (HEAD and every other method is 405, every other path 404), as the broker's listener.
pub fn router(m: Arc<Metrics>) -> Router {
    Router::new().route(
        "/metrics",
        any(move |method: Method| {
            let m = m.clone();
            async move {
                if method != Method::GET {
                    let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
                    r.headers_mut()
                        .insert(header::ALLOW, HeaderValue::from_static("GET"));
                    return r;
                }
                let mut r: Response = m.render().into_response();
                r.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
                r
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_names_every_family() {
        let m = Metrics::new();
        m.connected(true);
        m.flow("selected");
        m.dropped("cap", 3);
        m.posted(2);
        let t = m.render();
        for needle in [
            "kubeclaw_flow_reader_connected 1",
            "kubeclaw_flow_reader_flows_total{kind=\"selected\"} 1",
            "kubeclaw_flow_reader_events_posted_total 2",
            "kubeclaw_flow_reader_events_dropped_total{kind=\"cap\"} 3",
        ] {
            assert!(t.contains(needle), "{needle}: {t}");
        }
    }
}

//! State shared by the in-process planes: the broker `AppState` built from `Fixtures`, the process-wide set-up and the
//! process-global observation of audit lines, egress events and metrics.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once};

use kubeclaw_broker::connect::{Resolver, TunnelConcurrency};
use kubeclaw_broker::egress_report::{self, Event, Outcome, Reporter, Sink};
use kubeclaw_broker::proxy::{hardened_client_builder_pinned, AppState, LOG_LINES};
use kubeclaw_broker::websocket::client_config_with_roots;
use kubeclaw_broker::{Catalog, DynamicEgress, PublicEgress};

use crate::fixtures::Fixtures;
use crate::plane::{EgressEvent, Observe};

static EVENTS: Mutex<Vec<EgressEvent>> = Mutex::new(Vec::new());

struct RecordingSink;

impl Sink for RecordingSink {
    fn send(&self, batch: Vec<Event>) -> Pin<Box<dyn Future<Output = Outcome> + Send + '_>> {
        Box::pin(async move {
            let mut events = EVENTS.lock().unwrap();
            for e in batch {
                events.push(EgressEvent {
                    entry: e.entry,
                    dest: e.dest,
                    reason: e.reason.to_string(),
                    workload: e.workload,
                    principal: e.principal,
                    turn: e.turn,
                    count: e.count,
                });
            }
            Outcome::Delivered
        })
    }
}

/// Process-wide set-up done once: crypto provider, log sink, and the egress reporter on a thread of its own (it must
/// outlive the per-test runtime that happens to start it first).
pub fn init_process() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        let reporter = Reporter::new(1024, 256);
        if egress_report::install(reporter.clone()) {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("reporter runtime");
                rt.block_on(reporter.run(RecordingSink, std::future::pending()));
            });
        }
    });
}

fn ca_roots(ca_pem: Option<&str>) -> rustls::RootCertStore {
    use base64::Engine;
    let mut roots = rustls::RootCertStore::empty();
    if let Some(pem) = ca_pem {
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .expect("CA pem is base64");
        roots
            .add(rustls::pki_types::CertificateDer::from(der))
            .expect("CA certificate");
    }
    roots
}

pub struct ProcessObs;

impl ProcessObs {
    fn log_lines() -> Vec<String> {
        LOG_LINES
            .get()
            .map(|l| l.lock().unwrap().clone())
            .unwrap_or_default()
    }
}

impl Observe for ProcessObs {
    fn audit_lines(&self, entry: &str) -> Vec<String> {
        let needle = format!(" entry={entry} ");
        Self::log_lines()
            .into_iter()
            .filter(|l| {
                (l.starts_with("kubeclaw-broker: audit ")
                    || l.starts_with("kubeclaw-broker: tunnel_audit "))
                    && l.contains(&needle)
            })
            .collect()
    }

    fn events(&self, entry: &str) -> Vec<EgressEvent> {
        EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.entry == entry)
            .cloned()
            .collect()
    }

    fn metrics(&self) -> String {
        kubeclaw_broker::metrics::render_all()
    }

    fn log_text(&self) -> String {
        let mut text = Self::log_lines().join("\n");
        for e in EVENTS.lock().unwrap().iter() {
            text.push_str(&format!("\n{e:?}"));
        }
        text
    }
}
pub fn build_state(fx: Fixtures) -> anyhow::Result<Arc<AppState>> {
    let ranges = fx.internal_ranges.clone();
    let ca = fx.ca_pem.clone();
    let ca_bytes = ca.as_deref().map(str::as_bytes);
    let resolver: Arc<dyn Resolver> = fx.resolver.clone();
    let catalog = Catalog {
        entries: fx.entries,
    };
    // Built from the catalog BEFORE into_servable consumes it, as the shipped binary does.
    let public = PublicEgress::new(&catalog, &ranges, None, ca_bytes, resolver.clone())?;
    let dynamic = DynamicEgress::new(fx.service_policy, &ranges, None, ca_bytes, resolver.clone())?;
    let catalog = catalog.into_servable(&ranges, None)?;
    let (mut http, static_pins) = hardened_client_builder_pinned(&ranges, None);
    if let Some(pem) = &ca {
        http = http.add_root_certificate(reqwest::Certificate::from_pem(pem.as_bytes())?);
    }
    Ok(Arc::new(AppState {
        catalog,
        keyring: fx.keyring,
        secrets: fx.secrets,
        http: http.build()?,
        static_pins,
        internal_ranges: ranges,
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: fx.idle_timeout,
        ws_concurrency: Arc::new(TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
        ws_tls_config: client_config_with_roots(ca_roots(ca.as_deref())),
        dynamic: Some(Arc::new(dynamic)),
        public: Some(Arc::new(public)),
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    }))
}

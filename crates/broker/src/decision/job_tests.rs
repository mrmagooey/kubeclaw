//! Unit tests of the job gate: every token class by mode and outcome, the refusal statuses and texts, the address
//! comparison, the audit warning, the test bypass and the source scans that keep every verify behind the gate.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::*;
use crate::catalog::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, PublicPolicy,
};
use crate::connect::Resolver;
use crate::decision::{testkit, DenyBody, Mode, RequestMeta, Verdict};
use crate::job_registry::{Fetch, RegistryTransport};
use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use crate::token::KeyRing;

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = crate::decision::JOB_SERIAL.lock().await;
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    if crate::egress_report::installed().is_none() {
        crate::egress_report::install(crate::egress_report::Reporter::new(1024, 256));
    }
    guard
}

struct FixedResolver;

#[async_trait::async_trait]
impl Resolver for FixedResolver {
    async fn lookup(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::new(
            "93.184.216.34".parse().unwrap(),
            port,
        )])
    }
}

struct Store;

#[async_trait::async_trait]
impl SecretStore for Store {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        Ok(StoredSecret {
            value: Zeroizing::new("sk-test".to_string()),
            binding: None,
        })
    }
    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }
    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

/// A registry that answers the same thing every time and counts the questions.
struct Fake {
    answer: Mutex<Fetch>,
    calls: AtomicUsize,
}

impl Fake {
    fn new(answer: Fetch) -> Arc<Fake> {
        Arc::new(Fake {
            answer: Mutex::new(answer),
            calls: AtomicUsize::new(0),
        })
    }
}

impl RegistryTransport for Fake {
    fn fetch(
        &self,
        _jid: Uuid,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = *self.answer.lock().unwrap();
        Box::pin(async move { answer })
    }
}

fn gate(answer: Fetch, mode: BindingMode) -> JobGate {
    let registry = JobRegistry::new(Fake::new(answer), Duration::from_secs(60));
    JobGate::new(Some(Arc::new(registry)), mode)
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn peer(s: &str) -> Option<SocketAddr> {
    Some(SocketAddr::new(ip(s), 40_000))
}

const ROOT: &str = "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f";

fn scope() -> crate::ScopeClaim {
    let scope = crate::TargetScope::parse(&serde_json::json!({
        "targets": [{ "host": "api.test" }]
    }))
    .unwrap();
    crate::ScopeClaim::Scoped {
        root: ROOT.parse().unwrap(),
        scope: Arc::new(scope),
    }
}

fn creds(ids: &[&str]) -> Vec<CredentialId> {
    ids.iter().map(|c| CredentialId((*c).to_string())).collect()
}

fn job_token(ring: &KeyRing, n: u128, scoped: bool, cred_ids: &[&str]) -> String {
    let claim = if scoped {
        scope()
    } else {
        crate::ScopeClaim::Unscoped
    };
    ring.mint_job_with_services(
        Uuid::from_u128(n),
        "user:alice",
        &creds(cred_ids),
        "",
        &[],
        Duration::from_secs(60),
        &claim,
    )
    .unwrap()
}

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
}

fn entries() -> Vec<CatalogEntry> {
    let hosts = serde_json::json!({ "entries": [
        {"id": "s-bearer", "host": "api.test", "port": 443, "position": "header", "base_url_envs": {},
         "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}},
        {"id": "s-ws", "host": "ws.test", "port": 443, "position": "header", "base_url_envs": {},
         "websocket": true, "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}},
    ]});
    let mut all = Catalog::from_json(&hosts).unwrap().entries;
    all.push(CatalogEntry {
        requests: None,
        websocket: false,
        id: "pub-1".to_string(),
        destination: Destination::Public {
            public: PublicPolicy {
                hosts: vec!["api.pub.test".to_string()],
                any_public: false,
                ports: vec![443],
                allow_private_cidrs: vec![],
            },
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    });
    all
}

fn rig(gate: JobGate) -> Rig {
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        entries(),
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        Arc::new(FixedResolver),
        Arc::new(Store),
    );
    Rig {
        state: testkit::with_gate(state, gate),
        ring,
    }
}

async fn run_gate(
    rig: &Rig,
    token: &str,
    peer: Option<SocketAddr>,
) -> Result<Option<JobRef>, Deny> {
    let claims = rig.ring.verify(token).unwrap();
    job_gate(&DecisionCtx::new(&rig.state), &claims, peer, "e").await
}

/// Every series of `family`, `labels -> value`.
fn series(family: &str) -> HashMap<String, u64> {
    crate::metrics::render_all()
        .lines()
        .filter(|l| l.starts_with(family))
        .filter_map(|l| {
            let (name, value) = l.rsplit_once(' ')?;
            Some((name.to_string(), value.parse().ok()?))
        })
        .collect()
}

/// The series that moved between two snapshots, with by how much.
fn moved(before: &HashMap<String, u64>, after: &HashMap<String, u64>) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = after
        .iter()
        .filter_map(|(k, v)| {
            let d = v - before.get(k).copied().unwrap_or(0);
            (d > 0).then(|| (k.clone(), d))
        })
        .collect();
    out.sort();
    out
}

const BINDING: &str = "kubeclaw_broker_pod_binding_total";
const REFUSED: &str = "kubeclaw_broker_job_token_refused_total";

fn binding_series(mode: &str, outcome: &str) -> String {
    format!("{BINDING}{{mode=\"{mode}\",outcome=\"{outcome}\"}}")
}

fn refused_series(reason: &str) -> String {
    format!("{REFUSED}{{reason=\"{reason}\"}}")
}

#[test]
fn binding_mode_parses_exact_lower_case_and_defaults_to_audit() {
    assert_eq!(BindingMode::parse(None).unwrap(), BindingMode::Audit);
    assert_eq!(BindingMode::parse(Some("")).unwrap(), BindingMode::Audit);
    assert_eq!(
        BindingMode::parse(Some("audit")).unwrap(),
        BindingMode::Audit
    );
    assert_eq!(BindingMode::parse(Some("off")).unwrap(), BindingMode::Off);
    assert_eq!(
        BindingMode::parse(Some("enforce")).unwrap(),
        BindingMode::Enforce
    );
    for bad in [
        "Enforce", "OFF", " audit", "audit ", "on", "true", "1", "enforced",
    ] {
        let err = BindingMode::parse(Some(bad)).unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_BROKER_POD_BINDING"), "{bad}: {err}");
    }
}

/// Spec 4.7: every token class by mode and outcome. `None` admits, `Some(reason)` refuses with it.
#[tokio::test(start_paused = true)]
async fn binding_mode_table() {
    let _g = serial().await;
    use BindingMode::{Audit, Enforce, Off};
    type Row = (BindingMode, bool, Option<Reason>);
    // (registry answer, peer, outcome label, the rows)
    let cases: Vec<(&str, Fetch, Option<SocketAddr>, Vec<Row>)> = vec![
        (
            "match",
            Fetch::Live(Some(ip("10.1.2.3"))),
            peer("10.1.2.3"),
            vec![
                (Off, false, None),
                (Audit, false, None),
                (Enforce, false, None),
                (Off, true, None),
                (Audit, true, None),
                (Enforce, true, None),
            ],
        ),
        (
            "mismatch",
            Fetch::Live(Some(ip("10.1.2.3"))),
            peer("10.9.9.9"),
            vec![
                (Off, false, None),
                (Audit, false, None),
                (Enforce, false, Some(Reason::PeerMismatch)),
                (Off, true, Some(Reason::PeerMismatch)),
                (Audit, true, Some(Reason::PeerMismatch)),
                (Enforce, true, Some(Reason::PeerMismatch)),
            ],
        ),
        (
            "peer_missing",
            Fetch::Live(Some(ip("10.1.2.3"))),
            None,
            vec![
                (Off, false, None),
                (Audit, false, None),
                (Enforce, false, Some(Reason::PeerMismatch)),
                (Off, true, Some(Reason::PeerMismatch)),
                (Audit, true, Some(Reason::PeerMismatch)),
                (Enforce, true, Some(Reason::PeerMismatch)),
            ],
        ),
        (
            "unregistered",
            Fetch::Live(None),
            peer("10.1.2.3"),
            vec![
                (Off, false, None),
                (Audit, false, None),
                (Enforce, false, Some(Reason::PeerUnregistered)),
                (Off, true, Some(Reason::PeerUnregistered)),
                (Audit, true, Some(Reason::PeerUnregistered)),
                (Enforce, true, Some(Reason::PeerUnregistered)),
            ],
        ),
    ];
    for (outcome, answer, from, rows) in cases {
        for (mode, scoped, want) in rows {
            let r = rig(gate(answer, mode));
            let token = job_token(&r.ring, 1, scoped, &[]);
            let (b, f) = (series(BINDING), series(REFUSED));
            let got = run_gate(&r, &token, from).await;
            let case = format!("{outcome} {mode:?} scoped={scoped}");
            match (&got, want) {
                (Ok(Some(job)), None) => {
                    assert_eq!(job.binds, scoped || mode == Enforce, "{case}");
                    assert_eq!(job.jid, Uuid::from_u128(1), "{case}");
                    assert_eq!(
                        job.kind,
                        if scoped {
                            JobTokenKind::Scoped
                        } else {
                            JobTokenKind::Unscoped
                        },
                        "{case}"
                    );
                }
                (Err(deny), Some(reason)) => assert_eq!(deny.reason, reason, "{case}"),
                _ => panic!(
                    "{case}: got {:?}, want {want:?}",
                    got.as_ref().map(|j| j.is_some())
                ),
            }
            // The counters: nothing in `off` for an unscoped token; else one binding series; one refusal when refused.
            let counted_mode = if scoped || mode == Enforce {
                "enforce"
            } else {
                "audit"
            };
            let want_binding = if !scoped && mode == Off {
                vec![]
            } else {
                vec![(binding_series(counted_mode, outcome), 1)]
            };
            assert_eq!(moved(&b, &series(BINDING)), want_binding, "{case}");
            let want_refused = want
                .map(|r| vec![(refused_series(r.as_str()), 1)])
                .unwrap_or_default();
            assert_eq!(moved(&f, &series(REFUSED)), want_refused, "{case}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn scoped_token_ignores_the_mode() {
    let _g = serial().await;
    for mode in [BindingMode::Off, BindingMode::Audit, BindingMode::Enforce] {
        let r = rig(gate(Fetch::Live(Some(ip("10.1.2.3"))), mode));
        let token = job_token(&r.ring, 2, true, &[]);
        let denied = run_gate(&r, &token, peer("10.7.7.7")).await.unwrap_err();
        assert_eq!(denied.reason, Reason::PeerMismatch, "{mode:?}");
        let job = run_gate(&r, &token, peer("10.1.2.3"))
            .await
            .unwrap()
            .unwrap();
        assert!(job.binds, "{mode:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn peer_missing_is_peer_mismatch_in_enforce() {
    let _g = serial().await;
    let r = rig(gate(
        Fetch::Live(Some(ip("10.1.2.3"))),
        BindingMode::Enforce,
    ));
    let token = job_token(&r.ring, 3, false, &[]);
    let told = || {
        crate::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|l| {
                l.contains("a job token was refused because the request has no peer address")
            })
            .count()
    };
    let before = series(BINDING);
    // The line carries no job id, so count the lines before this test's first refusal and compare against that.
    let lines_before = told();
    let denied = run_gate(&r, &token, None).await.unwrap_err();
    assert_eq!(denied.reason, Reason::PeerMismatch);
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(
        moved(&before, &series(BINDING)),
        vec![(binding_series("enforce", "peer_missing"), 1)]
    );
    // The missing peer is told to the operator once per gate, not per request.
    assert_eq!(told(), lines_before + 1);
    for _ in 0..3 {
        run_gate(&r, &token, None).await.unwrap_err();
    }
    assert_eq!(told(), lines_before + 1);
}

#[tokio::test(start_paused = true)]
async fn ipv4_mapped_peer_equals_the_registered_ip() {
    let _g = serial().await;
    let r = rig(gate(
        Fetch::Live(Some(ip("10.1.2.3"))),
        BindingMode::Enforce,
    ));
    let token = job_token(&r.ring, 4, false, &[]);
    let mapped = Some(SocketAddr::new(ip("::ffff:10.1.2.3"), 5000));
    assert!(run_gate(&r, &token, mapped).await.unwrap().is_some());
    let other = Some(SocketAddr::new(ip("::ffff:10.1.2.4"), 5000));
    assert_eq!(
        run_gate(&r, &token, other).await.unwrap_err().reason,
        Reason::PeerMismatch
    );
    // A mapped registered address and a plain peer compare the same way.
    let r = rig(gate(
        Fetch::Live(Some(ip("::ffff:10.1.2.3"))),
        BindingMode::Enforce,
    ));
    let token = job_token(&r.ring, 4, false, &[]);
    assert!(run_gate(&r, &token, peer("10.1.2.3"))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test(start_paused = true)]
async fn ip_comparison_is_by_value_not_text() {
    let _g = serial().await;
    let r = rig(gate(Fetch::Live(Some(ip("fd00::1"))), BindingMode::Enforce));
    let token = job_token(&r.ring, 5, false, &[]);
    // `fd00::0:1` is `fd00::1` written differently; the port never matters.
    let from = Some(SocketAddr::new(ip("fd00::0:1"), 1));
    assert!(run_gate(&r, &token, from).await.unwrap().is_some());
    let from = Some(SocketAddr::new(ip("fd00::0:0001"), 65_535));
    assert!(run_gate(&r, &token, from).await.unwrap().is_some());
    let from = Some(SocketAddr::new(ip("fd00::2"), 1));
    assert_eq!(
        run_gate(&r, &token, from).await.unwrap_err().reason,
        Reason::PeerMismatch
    );
}

#[tokio::test(start_paused = true)]
async fn an_ended_job_is_refused_in_every_mode_even_when_the_peer_matches() {
    let _g = serial().await;
    for mode in [BindingMode::Off, BindingMode::Audit, BindingMode::Enforce] {
        for scoped in [false, true] {
            let r = rig(gate(Fetch::Ended, mode));
            let token = job_token(&r.ring, 6, scoped, &[]);
            let before = series(REFUSED);
            let denied = run_gate(&r, &token, peer("10.1.2.3")).await.unwrap_err();
            assert_eq!(denied.reason, Reason::JobEnded, "{mode:?} scoped={scoped}");
            assert_eq!(denied.status, StatusCode::FORBIDDEN);
            assert_eq!(
                moved(&before, &series(REFUSED)),
                vec![(refused_series("job_ended"), 1)]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn audit_logs_once_per_cache_entry() {
    let _g = serial().await;
    let r = rig(gate(Fetch::Live(Some(ip("10.1.2.3"))), BindingMode::Audit));
    let (one, two) = (Uuid::from_u128(0xa11), Uuid::from_u128(0xa12));
    let t1 = job_token(&r.ring, 0xa11, false, &[]);
    let t2 = job_token(&r.ring, 0xa12, false, &[]);
    for _ in 0..3 {
        assert!(run_gate(&r, &t1, peer("10.9.9.9")).await.unwrap().is_some());
    }
    assert!(run_gate(&r, &t2, peer("10.9.9.8")).await.unwrap().is_some());
    let with = |jid: Uuid| -> Vec<String> {
        crate::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|l| l.contains("pod binding (audit)") && l.contains(&jid.to_string()))
            .cloned()
            .collect()
    };
    assert_eq!(with(one).len(), 1, "{:?}", with(one));
    assert_eq!(with(two).len(), 1);
    assert!(with(one)[0].ends_with("presented from 10.9.9.9, registered 10.1.2.3; allowed"));
    // A match logs nothing.
    let t3 = job_token(&r.ring, 0xa13, false, &[]);
    assert!(run_gate(&r, &t3, peer("10.1.2.3")).await.unwrap().is_some());
    assert!(with(Uuid::from_u128(0xa13)).is_empty());
}

#[tokio::test(start_paused = true)]
async fn legacy_broker_token_with_a_uuid_workload_is_counted_and_accepted() {
    let _g = serial().await;
    // No registry at all: a legacy token never asks one.
    let r = rig(JobGate::new(None, BindingMode::Enforce));
    let legacy = r
        .ring
        .mint(
            &Uuid::from_u128(9).to_string(),
            "user:alice",
            &creds(&[]),
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap();
    let before = series("kubeclaw_broker_legacy_job_token_total");
    assert_eq!(run_gate(&r, &legacy, None).await.unwrap(), None);
    assert_eq!(
        moved(&before, &series("kubeclaw_broker_legacy_job_token_total")).len(),
        1
    );
    // A channel or capability workload is not a Job token and is not counted.
    let other = r
        .ring
        .mint(
            "capability:crm",
            "user:alice",
            &creds(&[]),
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap();
    let before = series("kubeclaw_broker_legacy_job_token_total");
    assert_eq!(run_gate(&r, &other, None).await.unwrap(), None);
    assert!(moved(&before, &series("kubeclaw_broker_legacy_job_token_total")).is_empty());
}

/// The per-call user-credential token carries no `jid`, so the gate never
/// asks the registry about it and never binds it, whatever the mode and even with no registry at all.
#[tokio::test(start_paused = true)]
async fn the_per_call_user_credential_token_is_never_asked_of_the_registry() {
    use crate::token::{ServicePosition, SvcDescriptor, SvcSecret};
    let _g = serial().await;
    let owner = Uuid::from_u128(77);
    let svc = SvcDescriptor {
        id: Uuid::from_u128(5),
        owner: Some(owner),
        host: "api.test".into(),
        port: 443,
        path_prefix: String::new(),
        position: ServicePosition::Bearer,
        secret: SvcSecret::Managed { key: "k".into() },
        template: false,
    };
    for registry in [None, Some(Fake::new(Fetch::Ended))] {
        let calls = registry.clone();
        let gate = match registry {
            None => JobGate::new(None, BindingMode::Enforce),
            Some(fake) => JobGate::new(
                Some(Arc::new(JobRegistry::new(fake, Duration::from_secs(60)))),
                BindingMode::Enforce,
            ),
        };
        let r = rig(gate);
        let token = r
            .ring
            .mint_user_credentials(
                "capability:crm",
                &owner.to_string(),
                std::slice::from_ref(&svc),
                "turn-1",
                Duration::from_secs(60),
                &scope(),
            )
            .unwrap();
        let claims = r.ring.verify(&token).unwrap();
        assert_eq!(claims.jid, "", "the user-credential token has no jid");
        // A foreign peer under enforce: a bound token would be refused; this one is a bearer token.
        let got = run_gate(&r, &token, peer("10.9.9.9")).await;
        assert_eq!(got.unwrap(), None);
        if let Some(fake) = calls {
            assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "no registry question");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn refusal_statuses_and_texts_are_exact() {
    let _g = serial().await;
    type Case = (
        Fetch,
        BindingMode,
        Option<SocketAddr>,
        Reason,
        u16,
        &'static str,
        bool,
    );
    let cases: Vec<Case> = vec![
        (
            Fetch::Ended,
            BindingMode::Audit,
            peer("10.1.2.3"),
            Reason::JobEnded,
            403,
            "this token belongs to a job that has ended",
            false,
        ),
        (
            Fetch::NotFound,
            BindingMode::Audit,
            peer("10.1.2.3"),
            Reason::JobUnknown,
            403,
            "this token belongs to a job the platform does not know",
            false,
        ),
        (
            Fetch::Live(Some(ip("10.1.2.3"))),
            BindingMode::Enforce,
            peer("10.9.9.9"),
            Reason::PeerMismatch,
            403,
            "this token cannot be used from this pod",
            false,
        ),
        (
            Fetch::Live(None),
            BindingMode::Enforce,
            peer("10.1.2.3"),
            Reason::PeerUnregistered,
            503,
            "this job's pod is not registered yet; retry",
            true,
        ),
        (
            Fetch::Unavailable,
            BindingMode::Audit,
            peer("10.1.2.3"),
            Reason::RegistryUnavailable,
            503,
            "the job registry is unavailable; retry",
            true,
        ),
    ];
    for (answer, mode, from, reason, status, text, retry) in cases {
        let r = rig(gate(answer, mode));
        let token = job_token(&r.ring, 7, false, &[]);
        let denied = run_gate(&r, &token, from).await.unwrap_err();
        assert_eq!(denied.reason, reason);
        assert_eq!(denied.status.as_u16(), status, "{reason:?}");
        assert!(
            matches!(denied.body, DenyBody::Text(t) if t == text),
            "{reason:?}"
        );
        let retry_after: Vec<_> = denied
            .headers
            .iter()
            .filter(|(n, _)| n == header::RETRY_AFTER)
            .collect();
        assert_eq!(retry_after.len(), usize::from(retry), "{reason:?}");
        if retry {
            assert_eq!(retry_after[0].1, "1");
        }
    }
}

fn path_meta(token: &str, target: &str, from: Option<SocketAddr>) -> RequestMeta {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("broker.test"));
    headers.insert(
        HeaderName::from_static("x-kubeclaw-token"),
        HeaderValue::from_str(token).unwrap(),
    );
    RequestMeta {
        mode: Mode::Path,
        method: Method::GET,
        target: target.to_string(),
        headers,
        body: Some(Bytes::new()),
        peer: from,
    }
}

fn connect_meta(token: &str, from: Option<SocketAddr>) -> RequestMeta {
    RequestMeta {
        mode: Mode::Connect,
        method: Method::CONNECT,
        target: "api.pub.test:443".to_string(),
        ..path_meta(token, "", from)
    }
}

fn websocket_meta(token: &str, from: Option<SocketAddr>) -> RequestMeta {
    let mut m = path_meta(token, "/s-ws/sock", from);
    m.mode = Mode::WebSocket;
    m.headers
        .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    m.headers
        .insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    m.headers
        .insert("sec-websocket-version", HeaderValue::from_static("13"));
    m.headers
        .insert("sec-websocket-key", HeaderValue::from_static("k"));
    m
}

async fn decide(rig: &Rig, m: RequestMeta) -> Verdict {
    crate::decision::decide(&DecisionCtx::new(&rig.state), m).await
}

fn denied(v: Verdict) -> Deny {
    match v {
        Verdict::Deny(d) => d,
        Verdict::Allow(a) => panic!("expected a refusal, got {a:?}"),
    }
}

async fn body_len(deny: Deny) -> (StatusCode, HeaderMap, usize) {
    let response = deny.into_response();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 16).await.unwrap();
    (parts.status, parts.headers, bytes.len())
}

#[tokio::test(start_paused = true)]
async fn peer_unregistered_and_registry_unavailable_are_503_with_retry_after_1() {
    let _g = serial().await;
    let cases = [
        (Fetch::Live(None), Reason::PeerUnregistered),
        (Fetch::Unavailable, Reason::RegistryUnavailable),
    ];
    for (answer, reason) in cases {
        let r = rig(gate(answer, BindingMode::Enforce));
        let token = job_token(&r.ring, 8, false, &["s-bearer", "s-ws", "pub-1"]);
        let from = peer("10.1.2.3");
        let verdicts = [
            (
                "path",
                decide(&r, path_meta(&token, "/s-bearer/v1/x", from)).await,
            ),
            ("connect", decide(&r, connect_meta(&token, from)).await),
            ("websocket", decide(&r, websocket_meta(&token, from)).await),
        ];
        for (plane, v) in verdicts {
            let d = denied(v);
            assert_eq!(d.reason, reason, "{plane}");
            let (status, headers, len) = body_len(d).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{plane}");
            assert_eq!(headers[header::RETRY_AFTER], "1", "{plane}");
            // A CONNECT answer has no body; the other two say why.
            assert_eq!(len == 0, plane == "connect", "{plane}: {len} bytes");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_403_connect_refusal_has_no_body_and_no_retry_after() {
    let _g = serial().await;
    let r = rig(gate(Fetch::Ended, BindingMode::Audit));
    let token = job_token(&r.ring, 10, false, &["pub-1"]);
    let d = denied(decide(&r, connect_meta(&token, peer("10.1.2.3"))).await);
    assert_eq!(d.reason, Reason::JobEnded);
    let (status, headers, len) = body_len(d).await;
    assert_eq!((status, len), (StatusCode::FORBIDDEN, 0));
    assert!(!headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test(start_paused = true)]
async fn an_admitted_request_carries_the_job_it_belongs_to() {
    let _g = serial().await;
    for (mode, binds) in [
        (BindingMode::Off, false),
        (BindingMode::Audit, false),
        (BindingMode::Enforce, true),
    ] {
        let r = rig(gate(Fetch::Live(Some(ip("10.1.2.3"))), mode));
        let token = job_token(&r.ring, 11, false, &["s-bearer", "pub-1", "s-ws"]);
        let exp = r.ring.verify(&token).unwrap().exp;
        let from = peer("10.1.2.3");
        for v in [
            decide(&r, path_meta(&token, "/s-bearer/v1/x", from)).await,
            decide(&r, connect_meta(&token, from)).await,
            decide(&r, websocket_meta(&token, from)).await,
        ] {
            let Verdict::Allow(a) = v else {
                panic!("expected an Allow in {mode:?}")
            };
            let job = a.job.expect("a Job token reaches the data plane");
            assert_eq!(
                job,
                JobRef {
                    jid: Uuid::from_u128(11),
                    exp,
                    binds,
                    kind: JobTokenKind::Unscoped
                }
            );
        }
    }
    // A token that is not a Job's carries nothing.
    let r = rig(JobGate::new(None, BindingMode::Enforce));
    let plain = r
        .ring
        .mint(
            "capability:crm",
            "user:alice",
            &creds(&["s-bearer"]),
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap();
    let Verdict::Allow(a) = decide(&r, path_meta(&plain, "/s-bearer/v1/x", None)).await else {
        panic!("expected an Allow")
    };
    assert_eq!(a.job, None);
}

#[tokio::test(start_paused = true)]
async fn refused_requests_are_reported_with_the_new_reasons() {
    let _g = serial().await;
    let reporter = crate::egress_report::installed().unwrap().clone();
    let cases = [
        (
            Fetch::Ended,
            BindingMode::Audit,
            peer("10.1.2.3"),
            "job_ended",
        ),
        (
            Fetch::NotFound,
            BindingMode::Audit,
            peer("10.1.2.3"),
            "job_unknown",
        ),
        (
            Fetch::Unavailable,
            BindingMode::Audit,
            peer("10.1.2.3"),
            "registry_unavailable",
        ),
        (
            Fetch::Live(Some(ip("10.1.2.3"))),
            BindingMode::Enforce,
            peer("10.9.9.9"),
            "peer_mismatch",
        ),
        (
            Fetch::Live(None),
            BindingMode::Enforce,
            peer("10.1.2.3"),
            "peer_unregistered",
        ),
    ];
    for (n, (answer, mode, from, word)) in cases.into_iter().enumerate() {
        let r = rig(gate(answer, mode));
        let id = 0x5000 + n as u128;
        let token = job_token(&r.ring, id, false, &["s-bearer"]);
        let d = denied(decide(&r, path_meta(&token, "/s-bearer/v1/x", from)).await);
        assert_eq!(d.reason.as_str(), word);
        let workload = Uuid::from_u128(id).to_string();
        let mine: Vec<_> = reporter
            .snapshot()
            .into_iter()
            .filter(|e| e.workload.as_deref() == Some(workload.as_str()))
            .collect();
        assert_eq!(mine.len(), 1, "{word}: {mine:?}");
        assert_eq!((mine[0].entry.as_str(), mine[0].reason), ("s-bearer", word));
        // The audit line carries the same word.
        let lines = crate::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("workload={workload} "))
                    && l.contains(&format!("decision=denied reason={word}"))),
            "{word}"
        );
    }
}

#[tokio::test]
async fn missing_registry_url_refuses_every_job_token() {
    let _g = serial().await;
    let ring = KeyRing::generate("k1");
    let (gate, lines) = startup(None, None, &[], &ring).unwrap();
    assert!(lines.iter().any(|l| l
        == "no job registry URL: the catalog has no kubeclaw-gateway entry; job tokens are refused until it has one"));
    let r = rig(gate);
    for scoped in [false, true] {
        let token = job_token(&r.ring, 12, scoped, &[]);
        let d = run_gate(&r, &token, peer("10.1.2.3")).await.unwrap_err();
        assert_eq!(d.reason, Reason::RegistryUnavailable, "scoped={scoped}");
        assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    }
}

#[tokio::test]
async fn startup_says_what_it_chose() {
    let ring = KeyRing::generate("k1");
    let entries: Vec<CatalogEntry> = serde_json::from_value(serde_json::json!([
        {"id": "kubeclaw-gateway", "host": "gw.ns.svc", "port": 8081, "scheme": "http"}
    ]))
    .unwrap();
    let (gate, lines) = startup(Some("enforce"), Some("90"), &entries, &ring).unwrap();
    assert_eq!(gate.mode(), BindingMode::Enforce);
    assert!(gate.registry().is_some());
    assert_eq!(
        lines,
        ["job registry at http://gw.ns.svc:8081/v1/broker/jobs; pod binding enforce; stale grace 90 s"]
    );
    let (gate, lines) = startup(None, None, &entries, &ring).unwrap();
    assert_eq!(gate.mode(), BindingMode::Audit);
    assert_eq!(
        lines,
        [
            "job registry at http://gw.ns.svc:8081/v1/broker/jobs; pod binding audit; stale grace 60 s",
            "pod binding is audit: an unscoped job token presented from another pod is accepted; scoped tokens are always \
             bound; switch to enforce when kubeclaw_broker_pod_binding_total shows only outcome=\"match\"",
        ]
    );
    let (_, lines) = startup(Some("off"), None, &entries, &ring).unwrap();
    assert!(lines[1].starts_with("pod binding is off: "), "{lines:?}");
    // A bad setting stops the start and names the variable.
    let err = startup(Some("sometimes"), None, &entries, &ring)
        .err()
        .unwrap();
    assert!(err.to_string().contains("KUBECLAW_BROKER_POD_BINDING"));
    let err = startup(None, Some("901"), &entries, &ring).err().unwrap();
    assert!(err
        .to_string()
        .contains("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS"));
}

#[tokio::test]
async fn no_production_constructor_returns_the_test_bypass() {
    let _g = serial().await;
    let ring = KeyRing::generate("k1");
    // Every way production code builds a gate, handed a token of a Job nobody registered, refuses it.
    let entries: Vec<CatalogEntry> = serde_json::from_value(serde_json::json!([
        {"id": "kubeclaw-gateway", "host": "127.0.0.1", "port": 1, "scheme": "http"}
    ]))
    .unwrap();
    let mut gates = vec![
        JobGate::new(None, BindingMode::Off),
        JobGate::new(None, BindingMode::Audit),
        JobGate::new(None, BindingMode::Enforce),
        startup(None, None, &[], &ring).unwrap().0,
    ];
    gates.push(startup(Some("off"), None, &entries, &ring).unwrap().0);
    for gate in gates {
        let r = rig(gate);
        let token = job_token(&r.ring, 13, false, &[]);
        let outcome = run_gate(&r, &token, peer("10.1.2.3")).await;
        assert!(
            outcome.is_err(),
            "a production gate admitted an unregistered Job"
        );
    }
    // The bypass is a test-only constructor and a test-only field, and nothing that builds the shipped binary names it.
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let job_rs = std::fs::read_to_string(src.join("decision/job.rs")).unwrap();
    for needle in ["pub fn test_bypass", "    bypass: bool,"] {
        let at = job_rs.find(needle).expect(needle);
        let before: Vec<&str> = job_rs[..at].lines().rev().take(2).collect();
        assert!(
            before
                .iter()
                .any(|l| l.trim() == "#[cfg(any(test, feature = \"test-support\"))]"),
            "{needle} is not gated"
        );
    }
    let bin = std::fs::read_to_string(src.join("bin/kubeclaw-broker.rs")).unwrap();
    assert!(
        !production_code(&bin).contains("test_bypass"),
        "the shipped binary names the test bypass"
    );
    // No workspace crate turns the feature on for a shipped build: only the broker's own dev-dependency does.
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for dir in std::fs::read_dir(crates).unwrap().flatten() {
        let Ok(manifest) = std::fs::read_to_string(dir.path().join("Cargo.toml")) else {
            continue;
        };
        let mut section = String::new();
        for line in manifest.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                section = t.to_string();
            }
            if t.contains("test-support")
                && (t.starts_with("kubeclaw-broker") || t.starts_with("default"))
            {
                assert_eq!(
                    section,
                    "[dev-dependencies]",
                    "{}: {t}",
                    dir.path().display()
                );
            }
        }
    }
    let broker = std::fs::read_to_string(crates.join("broker/Cargo.toml")).unwrap();
    let default_line = broker
        .lines()
        .find(|l| l.trim_start().starts_with("default"))
        .unwrap_or("");
    assert!(!default_line.contains("test-support"), "{default_line}");
}

// ---- the source scan: every verify is followed by the gate ----

/// The code of a source text: block comments, line comments and string literals blanked, and every `#[cfg(test)]`
/// module item (with its brace-matched body) dropped; only module items are dropped, so a test-only `use` or function
/// near the top of a file hides nothing after it.
fn production_code(text: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match (c, next) {
            ('/', Some('/')) => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ('/', Some('*')) => {
                let mut depth = 1;
                i += 2;
                while i < chars.len() && depth > 0 {
                    match (chars[i], chars.get(i + 1)) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                        }
                        ('\n', _) => {
                            out.push('\n');
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            ('"', _) => {
                out.push('"');
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' {
                        i += 1;
                    }
                    if chars.get(i) == Some(&'\n') {
                        out.push('\n');
                    }
                    i += 1;
                }
                out.push('"');
                i += 1;
            }
            ('\'', Some(q)) if q != '\\' && chars.get(i + 2) == Some(&'\'') => {
                out.push_str("' '");
                i += 3;
            }
            ('\'', Some('\\')) if chars.get(i + 3) == Some(&'\'') => {
                out.push_str("' '");
                i += 4;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    drop_test_modules(&out)
}

fn drop_test_modules(code: &str) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let mut gated = lines[i].trim() == "#[cfg(test)]";
        let mut j = i + 1;
        while gated
            && lines
                .get(j)
                .is_some_and(|l| l.trim_start().starts_with("#["))
        {
            j += 1;
        }
        gated = gated
            && lines.get(j).is_some_and(|l| {
                let l = l.trim_start();
                l.starts_with("mod ")
                    || l.starts_with("pub mod ")
                    || l.starts_with("pub(crate) mod ")
            });
        if !gated {
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
            continue;
        }
        let (mut braces, mut opened) = (0i64, false);
        i = j;
        while i < lines.len() {
            for c in lines[i].chars() {
                match c {
                    '{' => {
                        braces += 1;
                        opened = true;
                    }
                    '}' => braces -= 1,
                    _ => {}
                }
            }
            i += 1;
            if (opened && braces <= 0) || (!opened && lines[i - 1].trim_end().ends_with(';')) {
                break;
            }
        }
    }
    out
}

/// `(name, body)` of every function with a body.
fn functions(code: &str) -> Vec<(String, String)> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = code[from..].find("fn ") {
        let start = from + at;
        from = start + 3;
        let prefix_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        if !prefix_ok {
            continue;
        }
        let name: String = code[start + 3..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let Some(open) = code[start..].find(['{', ';']).map(|o| start + o) else {
            continue;
        };
        if bytes[open] == b';' {
            continue;
        }
        let mut depth = 0i64;
        let mut end = open;
        for (k, c) in code[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + k;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push((name, code[open..=end].to_string()));
    }
    out
}

/// Where a function body verifies a token: `keyring.verify(`, `verify_capability(` and `verify_tunnel(`, except a
/// `verify_tunnel(..).is_ok()` probe (it only chooses which refusal to send).
fn verify_sites(body: &str) -> Vec<usize> {
    let mut sites = Vec::new();
    for pat in ["keyring.verify(", "verify_capability(", "verify_tunnel("] {
        let mut from = 0;
        while let Some(at) = body[from..].find(pat) {
            let at = from + at;
            from = at + pat.len();
            if pat == "verify_tunnel(" {
                let mut depth = 1;
                let mut end = from;
                for (k, c) in body[from..].char_indices() {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                end = from + k + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if body[end..].starts_with(".is_ok()") || body[end..].starts_with(".is_err()") {
                    continue;
                }
            }
            sites.push(at);
        }
    }
    sites
}

/// `(functions that verify a token, those among them with a verify the gate does not follow)`. The two verifier
/// wrappers and the `/verify/<entry>` route (it answers `valid`, it grants no egress) are exempt by name.
fn scan_verifies(text: &str) -> (Vec<String>, Vec<String>) {
    const EXEMPT: [&str; 3] = [
        "verify_capability",
        "verify_capability_token",
        "verify_handler",
    ];
    let (mut verifying, mut bad) = (Vec::new(), Vec::new());
    for (name, body) in functions(&production_code(text)) {
        let sites = verify_sites(&body);
        if EXEMPT.contains(&name.as_str()) || sites.is_empty() {
            continue;
        }
        verifying.push(name.clone());
        if sites.iter().any(|at| !body[*at..].contains("job_gate(")) {
            bad.push(name);
        }
    }
    (verifying, bad)
}

fn ungated_verifies(text: &str) -> Vec<String> {
    scan_verifies(text).1
}

fn rust_sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn job_gate_follows_every_verify() {
    let mut files = Vec::new();
    rust_sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 30, "the scan must see the broker sources");
    let (mut bad, mut verifying) = (Vec::new(), Vec::new());
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if name.ends_with("tests.rs") || name == "testkit.rs" {
            continue;
        }
        let (v, b) = scan_verifies(&std::fs::read_to_string(&f).unwrap());
        verifying.extend(v.into_iter().map(|n| format!("{name}::{n}")));
        bad.extend(b.into_iter().map(|n| format!("{name}::{n}")));
    }
    assert!(
        bad.is_empty(),
        "a verify without the job gate after it: {bad:#?}"
    );
    // The scan is not vacuous: the five decision files verify in these seven functions.
    for want in [
        "path.rs::authenticate",
        "public.rs::authenticate",
        "websocket.rs::authenticate",
        "dynamic.rs::authenticate",
        "connect.rs::authenticate",
        "connect.rs::pc_authenticate",
        "connect.rs::unparsed_authority",
    ] {
        assert!(
            verifying.contains(&want.to_string()),
            "{want} not seen: {verifying:?}"
        );
    }
}

#[test]
fn the_verify_scan_sees_what_it_should_miss_nothing_of() {
    // A verify with no gate after it is found.
    let bare = "fn a(k: &K) { let c = k.keyring.verify(t); use_it(c); }";
    assert_eq!(ungated_verifies(bare), ["a"]);
    // The gate before the verify does not count; after it does.
    let before = "async fn b() { job_gate(x).await; let c = ctx.0.keyring.verify(t); }";
    assert_eq!(ungated_verifies(before), ["b"]);
    let after = "async fn c() { let c = ctx.0.keyring.verify(t); job_gate(x).await; }";
    assert!(ungated_verifies(after).is_empty());
    // A test-only module early in the file hides nothing that follows it.
    let early = "#[cfg(test)]\nmod tests {\n fn t() { x.keyring.verify(a); }\n}\nfn d() { x.keyring.verify(b); }\n";
    assert_eq!(ungated_verifies(early), ["d"]);
    // A test-only `use` near the top hides nothing either.
    let early_use = "#[cfg(test)]\nuse foo::bar;\nfn e() { verify_capability(h, k, e); }\n";
    assert_eq!(ungated_verifies(early_use), ["e"]);
    // Comments and strings do not count as calls, in either direction.
    let quiet = "fn f() { // keyring.verify(x)\n let s = \"verify_capability(\"; }";
    assert!(ungated_verifies(quiet).is_empty());
    let hidden = "fn g() { let s = \"}\"; k.keyring.verify(t); }";
    assert_eq!(ungated_verifies(hidden), ["g"]);
    // A `verify_tunnel(..).is_ok()` probe only picks a refusal; the tunnel verifier otherwise counts.
    let probe = "fn p() { if k.keyring.verify_tunnel(&t).is_ok() { return; } }";
    assert!(ungated_verifies(probe).is_empty());
    let tunnel = "fn h() { ctx.0.keyring.verify_tunnel(t); }";
    assert_eq!(ungated_verifies(tunnel), ["h"]);
}

#[tokio::test(start_paused = true)]
async fn a_gate_refusal_on_a_verify_entry_over_a_path_is_audited_and_reported() {
    let _g = serial().await;
    let reporter = crate::egress_report::installed().unwrap().clone();
    let ring = KeyRing::generate("k1");
    let entries = Catalog::from_json(&serde_json::json!({ "entries": [
        {"id": "t-db", "algorithm": "hmac_sha256",
         "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}}
    ]}))
    .unwrap()
    .entries;
    let state = testkit::with_gate(
        testkit::state_with_ranges(
            entries,
            &["10.96.0.0/12".parse().unwrap()],
            ring.clone(),
            Arc::new(FixedResolver),
            Arc::new(Store),
        ),
        gate(Fetch::Ended, BindingMode::Audit),
    );
    let r = Rig { state, ring };
    // A path request to a verify entry is refused by the entry shape anyway; the gate runs first and must leave a trace.
    let token = job_token(&r.ring, 0x6001, false, &["t-db"]);
    let d = denied(decide(&r, path_meta(&token, "/t-db/x", peer("10.1.2.3"))).await);
    assert_eq!(d.reason, Reason::JobEnded);
    let workload = Uuid::from_u128(0x6001).to_string();
    let mine: Vec<_> = reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.workload.as_deref() == Some(workload.as_str()))
        .collect();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(
        (mine[0].entry.as_str(), mine[0].reason),
        ("t-db", "job_ended")
    );
    // The destination of a host-less refusal must be one the coordinator stores (its rule: host, port 1..=65535).
    assert_eq!(mine[0].dest, "-:1");
}

/// The egress events reported for the Job `id`.
fn events_of(
    reporter: &crate::egress_report::Reporter,
    id: u128,
) -> Vec<crate::egress_report::Event> {
    let workload = Uuid::from_u128(id).to_string();
    reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.workload.as_deref() == Some(workload.as_str()))
        .collect()
}

/// A gate refusal is reported on the routes that do not know a destination when the token is checked: a public entry's
/// path, a dynamic service, and a range entry whose target is not an address.
#[tokio::test(start_paused = true)]
async fn a_gate_refusal_is_reported_where_no_destination_is_known_yet() {
    let _g = serial().await;
    let reporter = crate::egress_report::installed().unwrap().clone();
    let mut all = entries();
    all.push(CatalogEntry {
        requests: None,
        websocket: false,
        id: "s-range".to_string(),
        destination: Destination::Range {
            cidr: "203.0.113.0/24".to_string(),
            ports: vec![443],
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    });
    let ring = KeyRing::generate("k1");
    let state = testkit::with_gate(
        testkit::state_with_ranges(
            all,
            &["10.96.0.0/12".parse().unwrap()],
            ring.clone(),
            Arc::new(FixedResolver),
            Arc::new(Store),
        ),
        gate(Fetch::Ended, BindingMode::Audit),
    );
    let r = Rig { state, ring };
    let svc = Uuid::from_u128(0x77);
    let cases = [
        (
            0x6101,
            "/pub-1/https/api.pub.test/x".to_string(),
            "pub-1".to_string(),
        ),
        (0x6102, format!("/s/{svc}/x"), format!("svc:{svc}")),
        (
            0x6103,
            "/s-range/not-an-address/x".to_string(),
            "s-range".to_string(),
        ),
    ];
    for (id, target, entry) in cases {
        let token = job_token(&r.ring, id, false, &["pub-1", "s-range"]);
        let d = denied(decide(&r, path_meta(&token, &target, peer("10.1.2.3"))).await);
        assert_eq!(d.reason, Reason::JobEnded, "{target}");
        let mine = events_of(&reporter, id);
        assert_eq!(mine.len(), 1, "{target}: {mine:?}");
        assert_eq!(
            (
                mine[0].entry.as_str(),
                mine[0].reason,
                mine[0].dest.as_str()
            ),
            (entry.as_str(), "job_ended", "-:1"),
            "{target}"
        );
    }
    // A token that does not verify stays unreported on these routes: nothing is known about its caller.
    let host = "unreported-invalid-token.pub.test";
    let d = denied(
        decide(
            &r,
            path_meta(
                "not-a-token",
                &format!("/pub-1/https/{host}/x"),
                peer("10.1.2.3"),
            ),
        )
        .await,
    );
    assert_eq!(d.reason, Reason::InvalidToken);
    assert!(
        !reporter.snapshot().iter().any(|e| e.dest.starts_with(host)),
        "an unverifiable token is not reported"
    );
}

/// A scoped CONNECT whose authority has no port is refused by the gate first, and that refusal is reported too.
#[tokio::test(start_paused = true)]
async fn a_gate_refusal_of_a_connect_without_a_port_is_reported() {
    let _g = serial().await;
    let reporter = crate::egress_report::installed().unwrap().clone();
    let r = rig(gate(Fetch::Ended, BindingMode::Audit));
    let token = job_token(&r.ring, 0x6104, true, &["pub-1"]);
    let mut meta = connect_meta(&token, peer("10.1.2.3"));
    meta.target = "api.pub.test".to_string();
    let d = denied(decide(&r, meta).await);
    assert_eq!(d.reason, Reason::JobEnded);
    let mine = events_of(&reporter, 0x6104);
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(
        (mine[0].reason, mine[0].dest.as_str()),
        ("job_ended", "-:1")
    );
}

// ---- the re-check of an open tunnel (paused clock, in-memory pipes: no real I/O to jump the clock) ----

/// A registry the test can change while a tunnel is open.
fn switchable(answer: Fetch, mode: BindingMode, grace: u64) -> (Arc<Fake>, JobGate) {
    let fake = Fake::new(answer);
    let registry = JobRegistry::new(fake.clone(), Duration::from_secs(grace));
    (fake, JobGate::new(Some(Arc::new(registry)), mode))
}

struct Pipe {
    copy: tokio::task::JoinHandle<(u64, u64)>,
    client: tokio::io::DuplexStream,
    upstream: tokio::io::DuplexStream,
}

/// Admits `token` through the gate, then runs a copy loop over two in-memory pipes with the re-check the data planes
/// would build for it.
async fn open_pipe(r: &Rig, token: &str, from: Option<SocketAddr>, idle: Duration) -> Pipe {
    let job = run_gate(r, token, from).await.unwrap();
    let who = Some(crate::egress_report::Actor {
        principal: "user:alice".into(),
        workload: r.ring.verify(token).unwrap().workload,
        turn: String::new(),
        scope_root: String::new(),
    });
    let recheck = crate::connect::job_recheck(&r.state, job, from, "e", "93.184.216.34:443", &who);
    let (client, mut near_client) = tokio::io::duplex(1024);
    let (upstream, mut near_upstream) = tokio::io::duplex(1024);
    let copy = tokio::spawn(async move {
        crate::connect::copy_with_idle_timeout(&mut near_client, &mut near_upstream, idle, recheck)
            .await
    });
    Pipe {
        copy,
        client,
        upstream,
    }
}

async fn moves_bytes(p: &mut Pipe) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    p.client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    p.upstream.read_exact(&mut buf).await.is_ok() && &buf == b"ping"
}

fn logged(needle: &str) -> bool {
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|l| l.contains(needle))
}

#[tokio::test(start_paused = true)]
async fn a_job_tunnel_is_closed_by_the_first_recheck_after_its_job_ends() {
    let _g = serial().await;
    let reporter = crate::egress_report::installed().unwrap().clone();
    let (fake, g) = switchable(Fetch::Live(Some(ip("10.1.2.3"))), BindingMode::Audit, 60);
    let r = rig(g);
    let token = job_token(&r.ring, 0x9001, false, &["s-bearer"]);
    let mut p = open_pipe(&r, &token, peer("10.1.2.3"), Duration::from_secs(3600)).await;
    assert!(moves_bytes(&mut p).await);

    let refused_before = series(REFUSED);
    *fake.answer.lock().unwrap() = Fetch::Ended;
    tokio::time::sleep(Duration::from_millis(9_900)).await;
    assert!(!p.copy.is_finished(), "nothing is cut between re-checks");
    assert!(
        moves_bytes(&mut p).await,
        "an exchange in flight is not cut"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        p.copy.is_finished(),
        "the re-check at ten seconds closed the tunnel"
    );

    let jid = Uuid::from_u128(0x9001);
    assert!(logged(&format!(
        "tunnel_revoked job={jid} reason=job_ended entry=e"
    )));
    assert_eq!(
        moved(&refused_before, &series(REFUSED)),
        vec![(refused_series("job_ended"), 1)]
    );
    let mine: Vec<_> = reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.workload.as_deref() == Some(jid.to_string().as_str()))
        .collect();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!((mine[0].entry.as_str(), mine[0].reason), ("e", "job_ended"));
}

#[tokio::test(start_paused = true)]
async fn a_recheck_never_keeps_a_silent_tunnel_open_past_its_idle_timeout() {
    let _g = serial().await;
    let (_fake, g) = switchable(Fetch::Live(Some(ip("10.1.2.3"))), BindingMode::Audit, 60);
    let r = rig(g);
    let token = job_token(&r.ring, 0x9002, false, &["s-bearer"]);
    let p = open_pipe(&r, &token, peer("10.1.2.3"), Duration::from_secs(25)).await;
    // Re-checks at 10 s and 20 s find the Job alive; the tunnel still idles out at 25 s.
    tokio::time::sleep(Duration::from_secs(24)).await;
    assert!(!p.copy.is_finished());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        p.copy.is_finished(),
        "ticks must not push the idle deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn with_the_registry_down_a_job_tunnel_survives_the_grace_then_closes() {
    let _g = serial().await;
    let (fake, g) = switchable(Fetch::Live(Some(ip("10.1.2.3"))), BindingMode::Audit, 60);
    let r = rig(g);
    let token = job_token(&r.ring, 0x9003, false, &["s-bearer"]);
    let mut p = open_pipe(&r, &token, peer("10.1.2.3"), Duration::from_secs(3600)).await;
    *fake.answer.lock().unwrap() = Fetch::Unavailable;
    tokio::time::sleep(Duration::from_secs(50)).await;
    assert!(
        moves_bytes(&mut p).await && !p.copy.is_finished(),
        "inside the grace"
    );
    tokio::time::sleep(Duration::from_secs(21)).await;
    assert!(p.copy.is_finished(), "beyond the grace");
    assert!(logged(&format!(
        "tunnel_revoked job={} reason=registry_unavailable entry=e",
        Uuid::from_u128(0x9003)
    )));
}

#[tokio::test(start_paused = true)]
async fn a_bound_tunnel_is_closed_when_its_address_stops_matching_and_an_unbound_one_is_not() {
    let _g = serial().await;
    for (mode, closes) in [(BindingMode::Enforce, true), (BindingMode::Audit, false)] {
        let (fake, g) = switchable(Fetch::Live(Some(ip("10.1.2.3"))), mode, 60);
        let r = rig(g);
        let token = job_token(&r.ring, 0x9004, false, &["s-bearer"]);
        let p = open_pipe(&r, &token, peer("10.1.2.3"), Duration::from_secs(3600)).await;
        *fake.answer.lock().unwrap() = Fetch::Live(Some(ip("10.1.2.4")));
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(p.copy.is_finished(), closes, "{mode:?}");
        p.copy.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_job_token_with_a_registry_gets_a_recheck() {
    let _g = serial().await;
    let (_fake, g) = switchable(Fetch::Live(None), BindingMode::Audit, 60);
    let r = rig(g);
    let job = JobRef {
        jid: Uuid::from_u128(0x9005),
        exp: i64::MAX,
        binds: false,
        kind: JobTokenKind::Unscoped,
    };
    let none = crate::connect::job_recheck(&r.state, None, None, "e", "1.2.3.4:5", &None);
    assert!(
        none.is_none(),
        "a tunnel token or a token without a job is never re-checked"
    );
    let some = crate::connect::job_recheck(&r.state, Some(job), None, "e", "1.2.3.4:5", &None);
    assert_eq!(some.unwrap().every, Duration::from_secs(10));
    // The harness bypass has no registry to ask.
    let bypass = rig(JobGate::test_bypass());
    assert!(
        crate::connect::job_recheck(&bypass.state, Some(job), None, "e", "1.2.3.4:5", &None)
            .is_none()
    );
}

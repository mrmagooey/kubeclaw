//! Tests of the access-log consumer, with hand-built entries and a fake clock.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::api::envoy::config::core::v3::Metadata;
use super::super::api::envoy::data::accesslog::v3::response_flags::Unauthorized;
use super::super::api::envoy::data::accesslog::v3::{
    HttpRequestProperties, HttpResponseProperties,
};
use super::*;
use crate::catalog::Catalog;
use crate::connect::{Resolver, TunnelConcurrency};
use crate::decision::testkit;
use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use crate::token::KeyRing;

const PATH_SECRET: &str = "SECRET-IN-PATH";

struct NoResolver;

#[async_trait::async_trait]
impl Resolver for NoResolver {
    async fn lookup(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no resolver"))
    }
}

struct NoStore;

#[async_trait::async_trait]
impl SecretStore for NoStore {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        Err(SecretError::Denied)
    }
    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }
    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

type Clock = Arc<Mutex<Instant>>;

struct Rig {
    als: AlsService,
    book: Arc<SlotBook>,
    state: Arc<AppState>,
    clock: Clock,
    started: Instant,
}

fn init() {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    if crate::egress_report::installed().is_none() {
        crate::egress_report::install(crate::egress_report::Reporter::new(1024, 256));
    }
}

fn rig_with(window: Duration, tunnels: usize) -> Rig {
    init();
    let entries: Vec<serde_json::Value> = (0..tunnels)
        .map(|i| {
            serde_json::json!({
                "id": format!("t-{i}"), "tunnel_host": "db.t.test", "tunnel_port": 5500 + i
            })
        })
        .collect();
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let state = testkit::state(
        catalog.entries,
        KeyRing::generate("k1"),
        Arc::new(NoResolver),
        Arc::new(NoStore),
    );
    let now = Instant::now();
    let clock: Clock = Arc::new(Mutex::new(now));
    let (c1, c2) = (clock.clone(), clock.clone());
    let book = Arc::new(SlotBook::new(
        move || *c1.lock().unwrap(),
        Duration::from_secs(6),
    ));
    let als = AlsService::with_clock(
        state.clone(),
        book.clone(),
        move || *c2.lock().unwrap(),
        window,
    );
    Rig {
        als,
        book,
        state,
        clock,
        started: now,
    }
}

fn rig() -> Rig {
    rig_with(ADOPT_WINDOW, 12)
}

impl Rig {
    fn advance(&self, secs: u64) {
        *self.clock.lock().unwrap() += Duration::from_secs(secs);
    }

    fn feed(&self, stream: u64, entries: &[HttpAccessLogEntry]) {
        self.als.process(stream, self.started, entries);
    }

    /// Takes the slot the way the ext_authz adapter does.
    fn take(&self, info: &SlotInfo, cap: usize) {
        let slot = crate::decision::CapSlot {
            kind: info.kind.unwrap(),
            key: info.key.clone(),
            permit: TunnelConcurrency::try_acquire_capped(&self.concurrency(info), &info.key, cap)
                .unwrap(),
        };
        self.book.take(info, Some(slot));
    }

    fn concurrency(&self, info: &SlotInfo) -> Arc<TunnelConcurrency> {
        match info.kind.unwrap() {
            CapKind::Tunnel => self.state.tunnel_concurrency.clone(),
            CapKind::WebSocket => self.state.ws_concurrency.clone(),
            CapKind::PublicConnect => self.state.public_connect_concurrency.clone(),
        }
    }
}

fn who_info(entry: &str, kind: Option<CapKind>, route: Route, n: u8) -> SlotInfo {
    let principal = "user:alice".to_string();
    let key = match kind {
        Some(CapKind::PublicConnect) => format!("{entry}\n{principal}"),
        Some(_) => entry.to_string(),
        None => String::new(),
    };
    let audit_kind = match route {
        Route::Static => "static",
        Route::Public => "public:443",
        Route::Dynamic => "dynamic",
        Route::Tunnel => "tunnel",
        Route::PublicConnect => "public",
        Route::WebSocket => "ws",
    };
    SlotInfo {
        id: [n; 16],
        entry: entry.to_string(),
        kind,
        key,
        route,
        principal,
        workload: "job-9".into(),
        turn: None,
        scope_root: String::new(),
        audit: super::super::slots::SlotAudit {
            dest: "10.1.2.3:5432".into(),
            kind: audit_kind.into(),
            authority: if route == Route::PublicConnect {
                "api.pub.test:443".into()
            } else {
                String::new()
            },
            pri: None,
            owner: None,
        },
    }
}

fn tunnel(entry: &str, n: u8) -> SlotInfo {
    who_info(entry, Some(CapKind::Tunnel), Route::Tunnel, n)
}

fn flags(names: &[&str]) -> ResponseFlags {
    let mut f = ResponseFlags::default();
    for n in names {
        match *n {
            "UF" => f.upstream_connection_failure = true,
            "UT" => f.upstream_request_timeout = true,
            "UR" => f.upstream_remote_reset = true,
            "URX" => f.upstream_retry_limit_exceeded = true,
            "UC" => f.upstream_connection_termination = true,
            "UO" => f.upstream_overflow = true,
            "UH" => f.no_healthy_upstream = true,
            "DC" => f.downstream_connection_termination = true,
            "SI" => f.stream_idle_timeout = true,
            "DI" => f.delay_injected = true,
            "UAEX" => f.unauthorized_details = Some(Unauthorized { reason: 1 }),
            other => panic!("unknown flag {other}"),
        }
    }
    f
}

struct Shape<'a> {
    kind: AccessLogType,
    slot: Option<&'a str>,
    flags: &'a [&'a str],
    code: u32,
    details: &'a str,
    sent: u64,
    received: u64,
    path: &'a str,
}

impl Default for Shape<'_> {
    fn default() -> Self {
        Shape {
            kind: AccessLogType::DownstreamEnd,
            slot: None,
            flags: &[],
            code: 200,
            details: "",
            sent: 0,
            received: 0,
            path: "/p",
        }
    }
}

fn log_entry(s: &Shape<'_>) -> HttpAccessLogEntry {
    let mut metadata = Metadata::default();
    if let Some(slot) = s.slot {
        let mut fields = std::collections::BTreeMap::new();
        fields.insert(
            "slot".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue(slot.to_string())),
            },
        );
        metadata
            .filter_metadata
            .insert(SLOT_NAMESPACE.to_string(), prost_types::Struct { fields });
    }
    HttpAccessLogEntry {
        common_properties: Some(AccessLogCommon {
            access_log_type: s.kind as i32,
            response_flags: Some(flags(s.flags)),
            upstream_transport_failure_reason: s.details.to_string(),
            metadata: Some(metadata),
            ..Default::default()
        }),
        request: Some(HttpRequestProperties {
            authority: "db.t.test:5432".into(),
            path: s.path.to_string(),
            original_path: s.path.to_string(),
            request_body_bytes: s.sent,
            ..Default::default()
        }),
        response: Some(HttpResponseProperties {
            response_code: Some(s.code),
            response_body_bytes: s.received,
            response_code_details: s.details.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn ev(kind: AccessLogType, info: &SlotInfo) -> HttpAccessLogEntry {
    log_entry(&Shape {
        kind,
        slot: Some(&info.encode()),
        ..Default::default()
    })
}

fn lines_with(needle: &str) -> Vec<String> {
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains(needle))
        .cloned()
        .collect()
}

fn requests(entry: &str, outcome: &str) -> u64 {
    let want = format!("entry=\"{entry}\"");
    let out = format!("outcome=\"{outcome}\"");
    crate::metrics::render_all()
        .lines()
        .find(|l| {
            l.starts_with("kubeclaw_broker_requests_total{")
                && l.contains(&want)
                && l.contains(&out)
        })
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn events_for(entry: &str) -> Vec<crate::egress_report::Event> {
    crate::egress_report::installed()
        .unwrap()
        .snapshot()
        .into_iter()
        .filter(|e| e.entry == entry)
        .collect()
}

// ---------------------------------------------------------------------------

#[test]
fn reason_table_maps_flags_and_transport_failure_text() {
    let tls = "TLS_error:|268435581:SSL routines:OPENSSL_internal:CERTIFICATE_VERIFY_FAILED:verify cert failed: verify_SAN_list";
    let cases: [(&[&str], &str, Option<Reason>); 15] = [
        (&["UF"], "", Some(Reason::DialFailed)),
        (
            &["UF"],
            "delayed connect error: 111",
            Some(Reason::DialFailed),
        ),
        (&["UF"], tls, Some(Reason::TlsFailed)),
        (&["UF"], "SSL handshake failed", Some(Reason::TlsFailed)),
        (&["UF"], "TLS handshake timed out", Some(Reason::TlsFailed)),
        (&["UT"], "", Some(Reason::UpstreamError)),
        (&["UR"], "", Some(Reason::UpstreamError)),
        (&["URX"], "", Some(Reason::UpstreamError)),
        (&["UC"], "", Some(Reason::UpstreamError)),
        (&["UO"], "", Some(Reason::UpstreamError)),
        (&["UH"], "", Some(Reason::UpstreamError)),
        (&["DC"], "", None),
        (&["SI"], "", None),
        (&["DI"], "", None),
        (&[], "", None),
    ];
    for (names, details, want) in cases {
        assert_eq!(
            reason_of(&flags(names), details),
            want,
            "{names:?} {details}"
        );
    }
    // A downstream flag next to an upstream one keeps the upstream failure.
    assert_eq!(
        reason_of(&flags(&["DC", "UT"]), ""),
        Some(Reason::UpstreamError)
    );
}

#[test]
fn only_open_periodic_and_end_entries_are_understood() {
    assert_eq!(
        EntryKind::of(AccessLogType::DownstreamTunnelSuccessfullyEstablished as i32),
        Some(EntryKind::Open)
    );
    assert_eq!(
        EntryKind::of(AccessLogType::DownstreamPeriodic as i32),
        Some(EntryKind::Refresh)
    );
    assert_eq!(
        EntryKind::of(AccessLogType::DownstreamEnd as i32),
        Some(EntryKind::Close)
    );
    assert_eq!(EntryKind::of(AccessLogType::DownstreamStart as i32), None);
    assert_eq!(EntryKind::of(AccessLogType::NotSet as i32), None);
    assert_eq!(EntryKind::of(9999), None);
}

#[test]
fn open_three_refreshes_then_close_releases_the_cap_and_prints_one_close_line() {
    let r = rig();
    let info = tunnel("t-life", 1);
    r.take(&info, 1);
    let c = r.concurrency(&info);
    assert!(TunnelConcurrency::try_acquire_capped(&c, &info.key, 1).is_none());
    r.feed(
        1,
        &[ev(
            AccessLogType::DownstreamTunnelSuccessfullyEstablished,
            &info,
        )],
    );
    for i in 1..=3u64 {
        r.advance(2);
        let e = log_entry(&Shape {
            kind: AccessLogType::DownstreamPeriodic,
            slot: Some(&info.encode()),
            sent: 10 * i,
            received: 100 * i,
            ..Default::default()
        });
        r.feed(1, &[e]);
        assert!(r.als.sweep() == 0, "refreshed slots do not expire");
    }
    assert_eq!(r.book.open_count(), 1);
    r.advance(1);
    let end = log_entry(&Shape {
        kind: AccessLogType::DownstreamEnd,
        slot: Some(&info.encode()),
        sent: 35,
        received: 350,
        ..Default::default()
    });
    r.feed(1, std::slice::from_ref(&end));
    assert_eq!(r.book.open_count(), 0);
    assert!(TunnelConcurrency::try_acquire_capped(&c, &info.key, 1).is_some());

    let connect = lines_with("entry=t-life dest=10.1.2.3:5432 decision=allowed");
    assert_eq!(connect.len(), 1, "{connect:?}");
    assert!(
        connect[0].starts_with("kubeclaw-broker: tunnel_audit event=connect principal=user:alice ")
    );
    let close =
        lines_with("tunnel_audit event=close principal=user:alice workload=job-9 entry=t-life ");
    assert_eq!(close.len(), 1, "{close:?}");
    assert!(
        close[0].contains("dest=10.1.2.3:5432 bytes_sent=35 bytes_received=350 duration_ms=7000 decision=closed reason=-"),
        "{}",
        close[0]
    );
    // A duplicate close entry changes nothing.
    r.feed(1, &[end]);
    assert_eq!(
        lines_with("event=close principal=user:alice workload=job-9 entry=t-life ").len(),
        1
    );
    assert_eq!(requests("t-life", "ok"), 1);
}

#[test]
fn a_tunnel_the_upstream_never_accepted_reports_the_failure_and_no_close_line() {
    let r = rig();
    let info = tunnel("t-dialfail", 2);
    r.take(&info, 8);
    let e = log_entry(&Shape {
        slot: Some(&info.encode()),
        flags: &["UF"],
        code: 502,
        details: "delayed connect error: 111",
        ..Default::default()
    });
    r.feed(1, &[e]);
    assert_eq!(r.book.open_count(), 0);
    let l = lines_with("entry=t-dialfail ");
    assert_eq!(l.len(), 1, "{l:?}");
    assert!(
        l[0].ends_with("decision=denied reason=dial_failed"),
        "{}",
        l[0]
    );
    assert!(l[0].starts_with("kubeclaw-broker: tunnel_audit event=connect principal=user:alice"));
    let events = events_for("t-dialfail");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0].reason, events[0].dest.as_str()),
        ("dial_failed", "10.1.2.3:5432")
    );
    assert_eq!(requests("t-dialfail", "upstream_error"), 1);
}

/// A periodic entry of a stream that is still dialling carries no response code (probed on the pinned Envoy
/// image). It keeps the slot alive but is not an established tunnel.
#[test]
fn a_slow_dial_is_not_established_by_periodic_entries_and_its_failure_is_reported() {
    for (route, kind, word) in [
        (Route::Tunnel, CapKind::Tunnel, "connect"),
        (Route::WebSocket, CapKind::WebSocket, "ws"),
    ] {
        let name = format!("slow-{word}");
        let r = rig();
        let info = who_info(&name, Some(kind), route, 3);
        r.take(&info, 8);
        let pending = |sent| {
            log_entry(&Shape {
                kind: AccessLogType::DownstreamPeriodic,
                slot: Some(&info.encode()),
                code: 0,
                sent,
                ..Default::default()
            })
        };
        // Three flush intervals of a dial that has not finished: alive, but no `allowed`, no `ok`.
        for _ in 0..3 {
            r.advance(2);
            r.feed(1, &[pending(0)]);
            assert_eq!(r.als.sweep(), 0, "the pending entries refresh the slot");
        }
        assert!(r.book.holds(&info.id));
        assert!(lines_with(&format!("entry={name} ")).is_empty());
        assert_eq!(requests(&name, "ok"), 0);
        // The dial then fails.
        let fail = log_entry(&Shape {
            slot: Some(&info.encode()),
            flags: &["UF"],
            code: 502,
            details: "delayed connect error: 111",
            ..Default::default()
        });
        r.feed(1, &[fail]);
        assert_eq!(r.book.open_count(), 0);
        let l = lines_with(&format!("entry={name} "));
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(
            l[0].ends_with("decision=denied reason=dial_failed"),
            "{}",
            l[0]
        );
        assert_eq!(events_for(&name).len(), 1);
        assert_eq!(requests(&name, "upstream_error"), 1);
        assert_eq!(requests(&name, "ok"), 0);
    }
}

/// The same dial that succeeds late: the first periodic entry WITH a code announces it, once.
#[test]
fn a_slow_dial_that_succeeds_is_announced_at_its_first_periodic_with_a_code() {
    let r = rig();
    let info = tunnel("slow-ok", 4);
    r.take(&info, 8);
    let pending = log_entry(&Shape {
        kind: AccessLogType::DownstreamPeriodic,
        slot: Some(&info.encode()),
        code: 0,
        ..Default::default()
    });
    r.advance(2);
    r.feed(1, &[pending]);
    assert!(lines_with("entry=slow-ok ").is_empty());
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &info)]);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &info)]);
    let l = lines_with("entry=slow-ok ");
    assert_eq!(l.len(), 1, "{l:?}");
    assert!(l[0].ends_with("decision=allowed reason=-"));
    assert_eq!(requests("slow-ok", "ok"), 1);
}

/// A WebSocket route is established by 101 only; a 200 with a held-open body keeps the slot alive and is announced
/// by nothing until the close says `relayed`. A CONNECT route is established by 200 only.
#[test]
fn a_periodic_entry_establishes_a_websocket_only_with_101_and_a_connect_only_with_200() {
    let r = rig();
    let ws = who_info("ws-est", Some(CapKind::WebSocket), Route::WebSocket, 110);
    r.take(&ws, 8);
    let periodic = |info: &SlotInfo, code: u32| {
        log_entry(&Shape {
            kind: AccessLogType::DownstreamPeriodic,
            slot: Some(&info.encode()),
            code,
            ..Default::default()
        })
    };
    r.feed(1, &[periodic(&ws, 200)]);
    assert!(lines_with("entry=ws-est ").is_empty());
    assert_eq!(requests("ws-est", "ok"), 0);
    r.feed(1, &[periodic(&ws, 101)]);
    let l = lines_with("entry=ws-est ");
    assert_eq!(l.len(), 1, "{l:?}");
    assert!(l[0].ends_with("decision=allowed reason=-"), "{l:?}");
    let cn = tunnel("conn-est", 111);
    r.take(&cn, 8);
    r.feed(1, &[periodic(&cn, 101)]);
    assert!(lines_with("entry=conn-est ").is_empty());
    r.feed(1, &[periodic(&cn, 200)]);
    assert_eq!(lines_with("entry=conn-est ").len(), 1);
}

#[test]
fn static_failure_and_success_use_the_static_audit_format() {
    let r = rig();
    let mut bad = who_info("s-fail", None, Route::Static, 3);
    bad.audit.dest = "api.test:443".into();
    let tls = log_entry(&Shape {
        slot: Some(&bad.encode()),
        flags: &["UF"],
        code: 502,
        details: "TLS_error:|268435581:SSL routines:OPENSSL_internal:CERTIFICATE_VERIFY_FAILED:verify cert failed: verify_SAN_list",
        path: &format!("/x?key={PATH_SECRET}"),
        ..Default::default()
    });
    r.feed(1, &[tls]);
    let l = lines_with("entry=s-fail ");
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(
        l[0],
        "kubeclaw-broker: audit principal=user:alice workload=job-9 entry=s-fail dest=api.test:443 decision=error reason=tls_failed"
    );
    let events = events_for("s-fail");
    assert_eq!(
        (events.len(), events[0].reason, events[0].dest.as_str()),
        (1, "tls_failed", "api.test:443")
    );

    let mut ok = who_info("s-ok", None, Route::Static, 4);
    ok.audit.dest = "api.test:443".into();
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &ok)]);
    let l = lines_with("entry=s-ok ");
    assert_eq!(
        l,
        vec!["kubeclaw-broker: audit principal=user:alice workload=job-9 entry=s-ok dest=api.test:443 decision=allowed reason=-".to_string()]
    );
    assert_eq!(requests("s-ok", "ok"), 1);
    assert!(events_for("s-ok").is_empty());
}

#[test]
fn public_and_dynamic_lines_match_their_rust_formats() {
    let r = rig();
    let mut p = who_info("p-pub", None, Route::Public, 5);
    p.audit.dest = "api.pub.test".into();
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &p)]);
    let l = lines_with("entry=p-pub kind=public");
    assert!(
        l.contains(&"kubeclaw-broker: audit principal=user:alice workload=job-9 entry=p-pub kind=public host=api.pub.test port=443 decision=allowed status=200 reason=-".to_string()),
        "{l:?}"
    );
    let e = log_entry(&Shape {
        slot: Some(&p.encode()),
        flags: &["UT"],
        code: 504,
        ..Default::default()
    });
    r.feed(1, &[e]);
    let l = lines_with("entry=p-pub kind=public host=api.pub.test port=443 decision=error");
    assert_eq!(l.len(), 1, "{l:?}");
    assert!(l[0].ends_with("status=- reason=upstream_error"), "{}", l[0]);
    assert!(events_for("p-pub")
        .iter()
        .any(|e| e.dest == "api.pub.test:443" && e.reason == "upstream_error"));

    let svc = uuid::Uuid::new_v4();
    let owner = uuid::Uuid::new_v4();
    let mut d = who_info(&format!("svc:{svc}"), None, Route::Dynamic, 6);
    d.turn = Some("turn-3".into());
    d.audit.dest = "svc.example.org:443".into();
    d.audit.pri = Some("pri-1".into());
    d.audit.owner = Some(owner.to_string());
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &d)]);
    let l = lines_with(&format!("entry=svc:{svc} "));
    assert_eq!(
        l,
        vec![format!(
            "kubeclaw-broker: audit principal=user:alice workload=job-9 pri=pri-1 entry=svc:{svc} owner={owner} dest=svc.example.org:443 decision=allowed reason=- turn=turn-3"
        )]
    );
    assert!(requests("dynamic", "ok") >= 1);
}

#[test]
fn a_scoped_slot_carries_its_scope_root_onto_every_line_it_writes() {
    const ROOT: &str = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";
    let r = rig();
    let mut s = who_info("sc-static", None, Route::Static, 21);
    s.scope_root = ROOT.into();
    s.audit.dest = "api.test:443".into();
    // The root survives the slot's wire form.
    assert_eq!(SlotInfo::decode(&s.encode()).unwrap().scope_root, ROOT);
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &s)]);
    assert_eq!(
        lines_with("entry=sc-static "),
        vec![format!("kubeclaw-broker: audit principal=user:alice workload=job-9 entry=sc-static dest=api.test:443 decision=allowed reason=- scope_root={ROOT}")]
    );
    let mut p = who_info("sc-pub", None, Route::Public, 22);
    p.scope_root = ROOT.into();
    p.audit.dest = "api.pub.test".into();
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &p)]);
    assert!(
        lines_with("entry=sc-pub ")[0].ends_with(&format!("status=200 reason=- scope_root={ROOT}")),
        "{:?}",
        lines_with("entry=sc-pub ")
    );
    let mut ws = who_info("sc-ws", Some(CapKind::WebSocket), Route::WebSocket, 23);
    ws.scope_root = ROOT.into();
    r.take(&ws, 8);
    r.feed(
        1,
        &[ev(
            AccessLogType::DownstreamTunnelSuccessfullyEstablished,
            &ws,
        )],
    );
    r.feed(
        1,
        &[log_entry(&Shape {
            slot: Some(&ws.encode()),
            sent: 5,
            received: 6,
            ..Default::default()
        })],
    );
    let l = lines_with("entry=sc-ws ");
    assert!(
        !l.is_empty() && l.iter().all(|x| x.ends_with(&format!("scope_root={ROOT}"))),
        "{l:?}"
    );
}

#[test]
fn websocket_and_public_connect_lines_match_their_rust_formats() {
    let r = rig();
    let ws = who_info("w-lines", Some(CapKind::WebSocket), Route::WebSocket, 7);
    r.take(&ws, 8);
    r.feed(
        1,
        &[ev(
            AccessLogType::DownstreamTunnelSuccessfullyEstablished,
            &ws,
        )],
    );
    let l = lines_with("entry=w-lines ");
    assert_eq!(
        l,
        vec!["kubeclaw-broker: tunnel_audit event=ws principal=user:alice workload=job-9 entry=w-lines dest=10.1.2.3:5432 decision=allowed reason=-".to_string()]
    );
    let end = log_entry(&Shape {
        slot: Some(&ws.encode()),
        sent: 5,
        received: 6,
        ..Default::default()
    });
    r.feed(1, &[end]);
    assert_eq!(
        lines_with("event=close principal=user:alice workload=job-9 entry=w-lines ").len(),
        1
    );

    let pc = who_info(
        "c-pub",
        Some(CapKind::PublicConnect),
        Route::PublicConnect,
        8,
    );
    r.take(&pc, 32);
    r.feed(
        1,
        &[ev(
            AccessLogType::DownstreamTunnelSuccessfullyEstablished,
            &pc,
        )],
    );
    let end = log_entry(&Shape {
        slot: Some(&pc.encode()),
        sent: 1,
        received: 2,
        ..Default::default()
    });
    r.feed(1, &[end]);
    let l = lines_with("entry=c-pub ");
    assert_eq!(l.len(), 2, "{l:?}");
    assert!(l[0].starts_with("kubeclaw-broker: tunnel_audit event=connect kind=public principal=user:alice workload=job-9 entry=c-pub host=api.pub.test:443 dest=10.1.2.3:5432 decision=allowed"));
    assert!(l[1].contains("event=close kind=public ") && l[1].contains("host=api.pub.test:443 dest=10.1.2.3:5432 bytes_sent=1 bytes_received=2 duration_ms="));
}

#[test]
fn an_unknown_slot_with_a_valid_encoding_is_adopted_and_a_garbled_one_is_dropped() {
    let r = rig();
    let stranger = tunnel("t-1", 11);
    let c = r.concurrency(&stranger);
    r.feed(5, &[ev(AccessLogType::DownstreamPeriodic, &stranger)]);
    assert_eq!(r.book.open_count(), 1);
    assert_eq!(c.held("t-1"), 1);
    // The same id again counts once.
    r.feed(5, &[ev(AccessLogType::DownstreamPeriodic, &stranger)]);
    assert_eq!(c.held("t-1"), 1);
    // An adopted slot was audited by the previous process: no "established" line now.
    assert!(lines_with("entry=t-1 ").is_empty());

    let before = r.book.open_count();
    for garbled in ["!!!", "AAAA", &"A".repeat(4000), ""] {
        let e = log_entry(&Shape {
            kind: AccessLogType::DownstreamPeriodic,
            slot: Some(garbled),
            ..Default::default()
        });
        r.feed(5, &[e]);
    }
    assert_eq!(r.book.open_count(), before);
    // The adopted slot closes normally and frees its count.
    r.feed(5, &[ev(AccessLogType::DownstreamEnd, &stranger)]);
    assert_eq!(c.held("t-1"), 0);
    assert_eq!(
        lines_with("event=close principal=user:alice workload=job-9 entry=t-1 ").len(),
        1
    );
}

#[test]
fn adoption_is_gated_by_window_catalog_cap_total_and_the_released_set() {
    // Window: past it, neither the process start nor an old stream may adopt; a new stream may.
    let r = rig_with(Duration::from_secs(10), 12);
    r.advance(11);
    let late = tunnel("t-2", 21);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &late)]);
    assert_eq!(r.book.open_count(), 0, "outside the window");
    let (id, fresh) = r.als.stream_started();
    r.als
        .process(id, fresh, &[ev(AccessLogType::DownstreamPeriodic, &late)]);
    assert_eq!(
        r.book.open_count(),
        1,
        "a reconnected stream opens a new window"
    );
    r.advance(11);
    let later = tunnel("t-3", 22);
    r.als
        .process(id, fresh, &[ev(AccessLogType::DownstreamPeriodic, &later)]);
    assert_eq!(r.book.open_count(), 1, "that window closed too");

    // Catalog: an entry the current catalog does not have is never adopted.
    let r = rig();
    let alien = tunnel("t-not-in-catalog", 31);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &alien)]);
    assert_eq!(r.book.open_count(), 0);

    // Per-key cap: the ninth tunnel of one entry is refused.
    let r = rig();
    for n in 0..10u8 {
        r.feed(
            1,
            &[ev(
                AccessLogType::DownstreamPeriodic,
                &tunnel("t-4", 40 + n),
            )],
        );
    }
    assert_eq!(r.book.open_count(), MAX_TUNNELS_PER_ENTRY);
    assert_eq!(
        r.state.tunnel_concurrency.held("t-4"),
        MAX_TUNNELS_PER_ENTRY
    );

    // Total bound across keys.
    let r = rig_with(ADOPT_WINDOW, 12);
    let r = Rig {
        als: AlsService::with_clock(
            r.state.clone(),
            r.book.clone(),
            {
                let c = r.clock.clone();
                move || *c.lock().unwrap()
            },
            ADOPT_WINDOW,
        )
        .with_adopt_total(3),
        ..r
    };
    for n in 0..6u8 {
        let info = tunnel(&format!("t-{}", 5 + usize::from(n)), 60 + n);
        r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &info)]);
    }
    assert_eq!(r.book.open_count(), 3);

    // Released in this process: never resurrected, by close, expiry or stream release.
    let r = rig();
    let held = tunnel("t-9", 71);
    r.take(&held, 8);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &held)]);
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &held)]);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &held)]);
    assert_eq!(r.book.open_count(), 0, "closed id stays closed");
    let lost = tunnel("t-10", 72);
    r.take(&lost, 8);
    r.advance(6);
    assert_eq!(r.als.sweep(), 1);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &lost)]);
    assert_eq!(r.book.open_count(), 0, "expired id stays expired");
    let broken = tunnel("t-11", 73);
    r.take(&broken, 8);
    r.feed(2, &[ev(AccessLogType::DownstreamPeriodic, &broken)]);
    r.als.stream_ended(2);
    assert_eq!(r.book.open_count(), 0);
    r.feed(3, &[ev(AccessLogType::DownstreamPeriodic, &broken)]);
    // A stream break with Envoy alive is different: the tunnel is re-reported and re-adopted.
    assert_eq!(r.book.open_count(), 1, "stream-released id is re-adoptable");
}

#[test]
fn a_broken_stream_releases_only_its_own_slots() {
    let r = rig();
    let (a, b) = (tunnel("t-6", 81), tunnel("t-7", 82));
    r.take(&a, 8);
    r.take(&b, 8);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &a)]);
    r.feed(2, &[ev(AccessLogType::DownstreamPeriodic, &b)]);
    r.als.stream_ended(1);
    assert!(!r.book.holds(&a.id));
    assert!(r.book.holds(&b.id));
    assert_eq!(r.state.tunnel_concurrency.held("t-6"), 0);
    assert_eq!(r.state.tunnel_concurrency.held("t-7"), 1);
}

#[test]
fn a_slot_envoy_never_logs_expires_through_the_sweep() {
    let r = rig();
    let info = tunnel("t-8", 91);
    r.take(&info, 8);
    r.advance(5);
    assert_eq!(r.als.sweep(), 0);
    r.advance(1);
    assert_eq!(r.als.sweep(), 1);
    assert_eq!(r.state.tunnel_concurrency.held("t-8"), 0);
}

#[tokio::test]
async fn the_background_task_expires_slots() {
    init();
    let entries =
        vec![serde_json::json!({"id": "t-bg", "tunnel_host": "db.t.test", "tunnel_port": 5999})];
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let state = testkit::state(
        catalog.entries,
        KeyRing::generate("k1"),
        Arc::new(NoResolver),
        Arc::new(NoStore),
    );
    let book = Arc::new(SlotBook::new(Instant::now, Duration::from_millis(30)));
    let als = Arc::new(AlsService::with_clock(
        state.clone(),
        book.clone(),
        Instant::now,
        ADOPT_WINDOW,
    ));
    let info = tunnel("t-bg", 92);
    let slot = crate::decision::CapSlot {
        kind: CapKind::Tunnel,
        key: "t-bg".into(),
        permit: TunnelConcurrency::try_acquire_capped(&state.tunnel_concurrency, "t-bg", 8)
            .unwrap(),
    };
    book.take(&info, Some(slot));
    let task = als.spawn_expiry(Duration::from_millis(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    while book.open_count() > 0 {
        assert!(Instant::now() < deadline, "the slot never expired");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    task.abort();
    assert_eq!(state.tunnel_concurrency.held("t-bg"), 0);
}

#[test]
fn adapter_denied_entries_are_not_counted_again() {
    let r = rig();
    // The adapter denied this request at Check time and recorded it. Envoy logs it with the UAEX flag and, for a
    // deny, no slot in dynamic metadata. A slot on a UAEX entry (forged or not) must not be counted either.
    let info = who_info("s-dbl", None, Route::Static, 93);
    let with_slot = log_entry(&Shape {
        slot: Some(&info.encode()),
        flags: &["UAEX"],
        code: 403,
        ..Default::default()
    });
    let without = log_entry(&Shape {
        slot: None,
        flags: &["UAEX"],
        code: 403,
        path: "/dbl-no-slot-marker",
        ..Default::default()
    });
    let no_flag_no_slot = log_entry(&Shape {
        slot: None,
        code: 403,
        path: "/dbl-no-slot-marker",
        ..Default::default()
    });
    r.feed(1, &[with_slot, without, no_flag_no_slot]);
    for outcome in [
        "ok",
        "denied",
        "unauthenticated",
        "upstream_error",
        "bad_request",
        "error",
        "not_found",
    ] {
        assert_eq!(requests("s-dbl", outcome), 0, "{outcome}");
    }
    assert!(lines_with("entry=s-dbl ").is_empty());
    assert!(events_for("s-dbl").is_empty());
    assert!(lines_with("dbl-no-slot-marker").is_empty());
    // The same request logged without the flag (an allow) is counted exactly once.
    r.feed(1, &[ev(AccessLogType::DownstreamEnd, &info)]);
    assert_eq!(requests("s-dbl", "ok"), 1);
}

#[test]
fn the_request_path_never_reaches_lines_events_or_metrics() {
    let r = rig();
    let mut info = who_info("s-leak", None, Route::Static, 94);
    info.audit.dest = "api.test:443".into();
    let path = format!("/v1/x?key={PATH_SECRET}");
    for (flag, code) in [(&[][..], 200u32), (&["UF"][..], 502), (&["UT"][..], 504)] {
        let e = log_entry(&Shape {
            slot: Some(&info.encode()),
            flags: flag,
            code,
            path: &path,
            ..Default::default()
        });
        r.feed(1, &[e]);
    }
    let t = tunnel("t-leak", 95);
    r.take(&t, 8);
    for kind in [
        AccessLogType::DownstreamTunnelSuccessfullyEstablished,
        AccessLogType::DownstreamPeriodic,
        AccessLogType::DownstreamEnd,
    ] {
        let e = log_entry(&Shape {
            kind,
            slot: Some(&t.encode()),
            path: &path,
            ..Default::default()
        });
        r.feed(1, &[e]);
    }
    assert!(!lines_with("entry=s-leak ").is_empty());
    for line in crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
    {
        assert!(!line.contains(PATH_SECRET), "{line}");
    }
    for event in crate::egress_report::installed().unwrap().snapshot() {
        assert!(!format!("{event:?}").contains(PATH_SECRET));
    }
    assert!(!crate::metrics::render_all().contains(PATH_SECRET));
}

#[test]
fn entries_of_other_log_types_and_slotless_entries_are_ignored() {
    let r = rig();
    let info = tunnel("t-1", 96);
    let mut start = ev(AccessLogType::DownstreamStart, &info);
    start.common_properties.as_mut().unwrap().access_log_type =
        AccessLogType::DownstreamStart as i32;
    let not_set = ev(AccessLogType::NotSet, &info);
    let empty = HttpAccessLogEntry::default();
    r.feed(1, &[start, not_set, empty]);
    assert_eq!(r.book.open_count(), 0);
}

#[test]
fn a_tunnel_is_counted_when_established_so_an_envoy_kill_still_counts_it() {
    let r = rig();
    let info = tunnel("t-killed", 101);
    r.take(&info, 8);
    r.feed(
        1,
        &[ev(
            AccessLogType::DownstreamTunnelSuccessfullyEstablished,
            &info,
        )],
    );
    assert_eq!(requests("t-killed", "ok"), 1);
    r.feed(1, &[ev(AccessLogType::DownstreamPeriodic, &info)]);
    assert_eq!(
        requests("t-killed", "ok"),
        1,
        "counted once, at the first Open"
    );
    r.als.stream_ended(1);
    assert_eq!(r.book.open_count(), 0);
    assert_eq!(requests("t-killed", "ok"), 1);
    // A tunnel that closes normally is not counted a second time.
    let done = tunnel("t-done", 102);
    r.take(&done, 8);
    r.feed(2, &[ev(AccessLogType::DownstreamPeriodic, &done)]);
    r.feed(2, &[ev(AccessLogType::DownstreamEnd, &done)]);
    assert_eq!(requests("t-done", "ok"), 1);
}

#[test]
fn a_websocket_the_upstream_answered_without_101_is_relayed_with_no_close_line() {
    let r = rig();
    let ws = who_info("w-relayed", Some(CapKind::WebSocket), Route::WebSocket, 103);
    r.take(&ws, 8);
    let end = log_entry(&Shape {
        slot: Some(&ws.encode()),
        code: 200,
        ..Default::default()
    });
    r.feed(1, &[end]);
    let l = lines_with("entry=w-relayed ");
    assert_eq!(
        l,
        vec!["kubeclaw-broker: tunnel_audit event=ws principal=user:alice workload=job-9 entry=w-relayed dest=10.1.2.3:5432 decision=relayed reason=-".to_string()]
    );
    assert_eq!(r.book.open_count(), 0);
    assert_eq!(requests("w-relayed", "ok"), 1);
}

#[test]
fn a_local_reply_is_counted_once_under_the_first_path_segment_label() {
    let r = rig();
    let local = |flags: &[&str], code, path: &str| {
        log_entry(&Shape {
            slot: None,
            flags,
            code,
            path,
            details: "request_payload_too_large",
            ..Default::default()
        })
    };
    let before = requests("t-11", "bad_request");
    let path = format!("/t-11/deep/er?key={PATH_SECRET}");
    r.feed(1, &[local(&[], 413, &path)]);
    assert_eq!(requests("t-11", "bad_request"), before + 1);
    // An authz-denied entry (UAEX) was counted by the adapter: not again.
    r.feed(1, &[local(&["UAEX"], 403, &path)]);
    r.feed(1, &[local(&["UAEX"], 413, &path)]);
    assert_eq!(requests("t-11", "bad_request"), before + 1);
    // Labels: dynamic prefix and unknown ids.
    let _series = super::super::NONE_SERIES.blocking_lock();
    let dyn_before = requests("dynamic", "bad_request");
    let none_before = requests("none", "bad_request");
    r.feed(
        1,
        &[local(&[], 413, &format!("/s/{}/x", uuid::Uuid::new_v4()))],
    );
    r.feed(1, &[local(&[], 413, &format!("/nope/x?key={PATH_SECRET}"))]);
    assert!(requests("dynamic", "bad_request") > dyn_before);
    assert!(requests("none", "bad_request") > none_before);
    // Nothing of the path or query is kept anywhere.
    for line in crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
    {
        assert!(!line.contains(PATH_SECRET), "{line}");
    }
    for event in crate::egress_report::installed().unwrap().snapshot() {
        assert!(!format!("{event:?}").contains(PATH_SECRET));
    }
    assert!(!crate::metrics::render_all().contains(PATH_SECRET));
    assert!(!crate::metrics::render_all().contains("deep"));
}

#[test]
fn the_probe_keeps_only_the_first_segment() {
    assert_eq!(first_segment_probe("/a/b?x=1"), "/a");
    assert_eq!(first_segment_probe("/a?x=1"), "/a");
    assert_eq!(first_segment_probe("a/b"), "/a");
    assert_eq!(first_segment_probe("/s/uuid/x?q"), "/s/");
    assert_eq!(first_segment_probe("/s"), "/s");
    assert_eq!(first_segment_probe(""), "/");
}

#[test]
fn control_routes_and_upstream_answers_without_a_slot_are_not_metered() {
    let _series = super::super::NONE_SERIES.blocking_lock();
    let r = rig();
    let none_before = requests("none", "ok");
    for path in ["/healthz", "/keys", "/keys.jwks", "/verify/abc"] {
        let mut e = log_entry(&Shape {
            code: 200,
            details: "via_upstream",
            path,
            ..Default::default()
        });
        e.common_properties.as_mut().unwrap().route_name = CONTROL_ROUTE.into();
        r.feed(1, &[e]);
        // Even a control-route entry that claims a local-reply detail is not metered.
        let mut e = log_entry(&Shape {
            code: 503,
            details: "upstream_reset_before_response_started",
            path,
            ..Default::default()
        });
        e.common_properties.as_mut().unwrap().route_name = CONTROL_ROUTE.into();
        r.feed(1, &[e]);
    }
    // No details at all, or via_upstream on another route: nothing proves Envoy answered.
    r.feed(
        1,
        &[log_entry(&Shape {
            code: 200,
            details: "",
            ..Default::default()
        })],
    );
    r.feed(
        1,
        &[log_entry(&Shape {
            code: 200,
            details: "via_upstream",
            ..Default::default()
        })],
    );
    assert_eq!(requests("none", "ok"), none_before);
}

#[test]
fn a_websocket_that_ended_with_no_response_is_not_audited_relayed() {
    let r = rig();
    let ws = who_info("w-gone", Some(CapKind::WebSocket), Route::WebSocket, 104);
    r.take(&ws, 8);
    r.feed(
        1,
        &[log_entry(&Shape {
            slot: Some(&ws.encode()),
            code: 0,
            ..Default::default()
        })],
    );
    assert!(lines_with("entry=w-gone ")
        .iter()
        .all(|l| !l.contains("relayed")));
    assert_eq!(r.book.open_count(), 0);
}

/// C3: Envoy's own 413 for the body of a request the decision had allowed carries response code details, so it is
/// metered `bad_request` as on the Rust plane (which refuses the body before any decision: no audit line, no `ok`).
#[test]
fn an_envoy_413_after_an_allow_is_a_bad_request_with_no_audit_line() {
    let r = rig();
    let info = who_info("s-big", None, Route::Static, 21);
    let (ok, bad) = (requests("s-big", "ok"), requests("s-big", "bad_request"));
    r.feed(
        1,
        &[log_entry(&Shape {
            slot: Some(&info.encode()),
            code: 413,
            details: "request_payload_too_large",
            ..Default::default()
        })],
    );
    assert_eq!(requests("s-big", "bad_request"), bad + 1);
    assert_eq!(requests("s-big", "ok"), ok);
    assert!(lines_with("entry=s-big ").is_empty());
    assert!(events_for("s-big").is_empty());
    // An upstream answer of the same status stays `ok` and is audited.
    let info = who_info("s-up413", None, Route::Static, 22);
    r.feed(
        1,
        &[log_entry(&Shape {
            slot: Some(&info.encode()),
            code: 413,
            details: "via_upstream",
            ..Default::default()
        })],
    );
    assert_eq!(requests("s-up413", "ok"), 1);
    assert_eq!(lines_with("entry=s-up413 ").len(), 1);
}

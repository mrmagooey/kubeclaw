//! Test harness for the real pinned Envoy image (feature `test-support`).
//!
//! Docker is used ONLY by the Envoy acceptance and conformance tests, with the
//! pre-pulled image `envoyproxy/envoy:distroless-v1.40.2` (env
//! `KUBECLAW_ENVOY_IMAGE` overrides the name), `--network host`, dynamic free
//! ports, containers named `kc-n3-<random>` and `docker rm -f` on drop.
//!
//! The four constants below are the decided outcomes of the Task 1 acceptance
//! tests (`tests/envoy_acceptance.rs`); each names a fallback that flips the
//! constant and a config block. Later tasks must not reopen them.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::Rng;
use tonic::{Request, Response, Status, Streaming};

use super::api::envoy::config::core::v3::{HeaderValue, HeaderValueOption};
use super::api::envoy::data::accesslog::v3::ResponseFlags;
use super::api::envoy::service::accesslog::v3::{
    access_log_service_server::{AccessLogService, AccessLogServiceServer},
    stream_access_logs_message::LogEntries,
    StreamAccessLogsMessage, StreamAccessLogsResponse,
};
use super::api::envoy::service::auth::v3::{
    authorization_server::{Authorization, AuthorizationServer},
    check_response::HttpResponse,
    CheckRequest, CheckResponse, DeniedHttpResponse, OkHttpResponse,
};
use super::api::google::rpc::Status as RpcStatus;

/// R1: one HCM serves path routes and CONNECT (decided by `r1_*`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    SingleHcm,
    SplitProxy8445,
}
pub const LAYOUT: Layout = Layout::SingleHcm;

/// M1: where the slot rides to the access log (decided by `m1_*`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotCarrier {
    Header,
    DynamicMetadata,
}
pub const SLOT_CARRIER: SlotCarrier = SlotCarrier::DynamicMetadata;

/// The dynamic-metadata namespace ext_authz stores `CheckResponse.dynamic_metadata`
/// under (the access log's `common_properties.metadata` carries it).
pub const SLOT_METADATA_NAMESPACE: &str = "envoy.filters.http.ext_authz";

/// M7: WebSocket sessions get periodic access-log refreshes (decided by `m7_*`).
pub const WS_REFRESH: bool = true;

/// Decision 3: how the strip-first filter is built (decided by `strip_*`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StripMode {
    Lua,
    EnumeratedList,
}
pub const STRIP_MODE: StripMode = StripMode::Lua;

/// The production config file (literal spec values, `# @tag` substitution lines).
pub const ENVOY_YAML: &str = include_str!("../../envoy/envoy.yaml");

const DEFAULT_IMAGE: &str = "envoyproxy/envoy:distroless-v1.40.2";

fn image() -> String {
    std::env::var("KUBECLAW_ENVOY_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_string())
}

/// Docker daemon reachable and the pinned image present locally. The tests
/// call `.expect(..)` on this: a missing prerequisite fails, never skips.
pub fn docker_available() -> Result<(), String> {
    let info = Command::new("docker")
        .arg("info")
        .output()
        .map_err(|e| format!("docker: {e}"))?;
    if !info.status.success() {
        return Err("docker info failed".into());
    }
    let img = image();
    let out = Command::new("docker")
        .args(["image", "inspect", &img])
        .output()
        .map_err(|e| format!("docker: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "image {img} is not pulled (no pulls are allowed in this cycle)"
        ));
    }
    Ok(())
}

/// A loopback port held for a child process (or a container on the host network) to bind, for as long as this value
/// lives.
///
/// Binding port 0 and closing the socket before the child binds (a plain `free_port()`) is a race: the kernel may hand
/// the same port to a parallel test, or use it as the source port of an outgoing connection, before the child binds it.
/// A child that cannot bind exits, and a test that expects nothing to listen on the port finds the other test's
/// listener there.
///
/// This socket is bound with SO_REUSEADDR and never listens. Linux then keeps the port out of every automatic choice
/// (`bind` to port 0 and the source port of `connect`), while a child that binds the same address explicitly with
/// SO_REUSEADDR (tokio's and std's `TcpListener::bind` both set it, and so does Envoy) still succeeds and listens.
/// Until something listens there, a connection to the port is refused, as to a free port.
#[derive(Debug)]
pub struct ReservedPort {
    pub port: u16,
    _socket: tokio::net::TcpSocket,
}

impl ReservedPort {
    /// `127.0.0.1:<port>`.
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }
}

/// Reserves a free loopback port (see [`ReservedPort`]). Needs no runtime.
pub fn reserve_port() -> ReservedPort {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind 127.0.0.1:0");
    let port = socket.local_addr().expect("local_addr").port();
    ReservedPort {
        port,
        _socket: socket,
    }
}

/// The listener ports of one test instance (Envoy's http, proxy, stats and health; the broker's authz, router and
/// health), reserved (see [`ReservedPort`]) until the last clone of this value is dropped.
#[derive(Clone, Debug)]
pub struct Ports {
    pub http: u16,
    pub proxy: u16,
    pub stats: u16,
    pub health: u16,
    pub authz: u16,
    pub router: u16,
    /// The broker's own health listener (Envoy mode), not Envoy's `health`.
    pub broker_health: u16,
    _held: Arc<[ReservedPort]>,
}

/// A loopback port nothing listens on: a connection to it is refused. It stays reserved (see [`ReservedPort`]) for the rest of
/// the process, so no other listener can appear on it, unlike a port bound and dropped.
pub fn closed_port() -> u16 {
    static HELD: std::sync::Mutex<Vec<ReservedPort>> = std::sync::Mutex::new(Vec::new());
    let r = reserve_port();
    let port = r.port;
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push(r);
    port
}

/// `N` reserved loopback ports. Each stays held while the next is drawn, so no two are equal.
pub fn reserve_ports<const N: usize>() -> [ReservedPort; N] {
    std::array::from_fn(|_| reserve_port())
}

impl Ports {
    pub fn new() -> Ports {
        let held = reserve_ports::<7>();
        let [http, proxy, stats, health, authz, router, broker_health] =
            held.each_ref().map(|r| r.port);
        Ports {
            http,
            proxy,
            stats,
            health,
            authz,
            router,
            broker_health,
            _held: Arc::new(held),
        }
    }
    /// Where a CONNECT client dials (`LAYOUT` decides; later tasks read only this).
    pub fn connect(&self) -> u16 {
        match LAYOUT {
            Layout::SingleHcm => self.http,
            Layout::SplitProxy8445 => self.proxy,
        }
    }
}

impl Default for Ports {
    fn default() -> Self {
        Ports::new()
    }
}

/// One optional replacement per `# @<tag>` of `envoy.yaml`. `None` keeps the
/// production value.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub addr_bind: Option<String>,
    pub port_http: Option<u16>,
    pub port_proxy: Option<u16>,
    pub port_stats: Option<u16>,
    pub port_health: Option<u16>,
    pub port_authz: Option<u16>,
    pub port_router: Option<u16>,
    pub path_roots: Option<String>,
    pub path_admin: Option<String>,
    pub mode_admin: Option<u32>,
    pub secs_idle: Option<String>,
    pub secs_public_idle: Option<String>,
    pub secs_stream_idle: Option<String>,
    pub bytes_heap: Option<u64>,
    pub conn_limit: Option<u32>,
    pub secs_overload_refresh: Option<String>,
}

impl Overrides {
    /// Loopback binds, the test's ports, and a world-accessible admin socket so
    /// the test (a different uid from the container's 65532) can read it back.
    /// `m6_*` renders with `Overrides::ports_only` instead to pin mode 0600.
    pub fn for_ports(p: &Ports) -> Overrides {
        let mut o = Overrides::ports_only(p);
        o.mode_admin = Some(0o666);
        o
    }
    pub fn ports_only(p: &Ports) -> Overrides {
        Overrides {
            addr_bind: Some("127.0.0.1".into()),
            port_http: Some(p.http),
            port_proxy: (LAYOUT == Layout::SplitProxy8445).then_some(p.proxy),
            port_stats: Some(p.stats),
            port_health: Some(p.health),
            port_authz: Some(p.authz),
            port_router: Some(p.router),
            ..Overrides::default()
        }
    }
    fn pairs(&self) -> Vec<(&'static str, Option<String>)> {
        vec![
            ("addr:bind", self.addr_bind.clone()),
            ("port:http", self.port_http.map(|v| v.to_string())),
            ("port:proxy", self.port_proxy.map(|v| v.to_string())),
            ("port:stats", self.port_stats.map(|v| v.to_string())),
            ("port:health", self.port_health.map(|v| v.to_string())),
            ("port:authz", self.port_authz.map(|v| v.to_string())),
            ("port:router", self.port_router.map(|v| v.to_string())),
            ("path:roots", self.path_roots.clone()),
            ("path:admin", self.path_admin.clone()),
            ("mode:admin", self.mode_admin.map(|v| v.to_string())),
            ("secs:idle", self.secs_idle.clone()),
            ("secs:public_idle", self.secs_public_idle.clone()),
            ("secs:stream_idle", self.secs_stream_idle.clone()),
            ("bytes:heap", self.bytes_heap.map(|v| v.to_string())),
            ("n:conn_limit", self.conn_limit.map(|v| v.to_string())),
            ("secs:overload_refresh", self.secs_overload_refresh.clone()),
        ]
    }
}

/// Replaces the value on every `# @<tag>` line named in `o`. The value is the
/// last whitespace-separated word before the marker. Panics if an overridden
/// tag appears on no line (a typo or a stale test must fail loudly).
pub fn render(template: &str, o: &Overrides) -> String {
    let mut out = template.to_string();
    for (tag, value) in o.pairs() {
        let Some(value) = value else { continue };
        let marker = format!(" # @{tag}");
        let mut hits = 0;
        let lines: Vec<String> = out
            .lines()
            .map(|line| match line.strip_suffix(&marker) {
                Some(head) => {
                    hits += 1;
                    let cut = head.rfind(' ').expect("tag line has a value word") + 1;
                    format!("{}{value}{marker}", &head[..cut])
                }
                None => line.to_string(),
            })
            .collect();
        assert!(hits > 0, "envoy.yaml has no line tagged `# @{tag}`");
        out = lines.join("\n") + "\n";
    }
    out
}

/// Runs `envoy --mode validate -c` on `cfg_yaml` in the pinned image (a
/// throwaway container named `kc-n3-validate-<random>`, removed on exit).
/// `Ok(stderr)` on exit 0, `Err(stderr)` otherwise.
pub fn validate_config(cfg_yaml: &str, roots_pem: &str) -> Result<String, String> {
    let suffix: u64 = rand::thread_rng().gen();
    let name = format!("kc-n3-validate-{suffix:016x}");
    let dir = std::env::temp_dir().join(&name);
    let (cfg, roots) = (dir.join("cfg"), dir.join("roots"));
    for d in [&cfg, &roots] {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::write(cfg.join("envoy.yaml"), cfg_yaml).map_err(|e| e.to_string())?;
    std::fs::write(roots.join("ca.pem"), roots_pem).map_err(|e| e.to_string())?;
    let out = Command::new("docker")
        .args(["run", "--rm", "--name", &name, "--user", "65532:65532"])
        .arg("-v")
        .arg(format!("{}:/cfg:ro", cfg.display()))
        .arg("-v")
        .arg(format!("{}:/roots:ro", roots.display()))
        .arg(image())
        .args(["--mode", "validate", "-c", "/cfg/envoy.yaml"])
        .output();
    let _ = Command::new("docker").args(["rm", "-f", &name]).output();
    let _ = std::fs::remove_dir_all(&dir);
    let out = out.map_err(|e| e.to_string())?;
    let text =
        String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    if out.status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

/// Host-side files mounted into the container.
pub struct Mounts {
    /// The PEM trust bundle written to `/roots/ca.pem`.
    pub roots_pem: String,
    /// Envoy `--concurrency` (connection pools are per worker; pool tests use 1).
    pub concurrency: u32,
}

impl Mounts {
    pub fn new(roots_pem: String) -> Mounts {
        Mounts {
            roots_pem,
            concurrency: 2,
        }
    }
}

/// A running Envoy container. `Drop` is `docker rm -f` plus removing its dirs.
pub struct EnvoyContainer {
    name: String,
    dir: PathBuf,
}

impl EnvoyContainer {
    pub fn start(cfg_yaml: String, mounts: Mounts) -> anyhow::Result<EnvoyContainer> {
        let suffix: u64 = rand::thread_rng().gen();
        let name = format!("kc-n3-{suffix:016x}");
        let dir = std::env::temp_dir().join(&name);
        let (cfg, roots, sock) = (dir.join("cfg"), dir.join("roots"), dir.join("sock"));
        for d in [&cfg, &roots, &sock] {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(cfg.join("envoy.yaml"), cfg_yaml)?;
        std::fs::write(roots.join("ca.pem"), mounts.roots_pem)?;
        // uid 65532 must be able to create the admin pipe.
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o777))?;
        let this = EnvoyContainer { name, dir };
        let base_id: u32 = rand::thread_rng().gen_range(1..(1 << 28));
        let out = Command::new("docker")
            .args(["run", "-d", "--name", &this.name, "--network", "host"])
            .args(["--user", "65532:65532", "--read-only", "--tmpfs", "/tmp"])
            .arg("-v")
            .arg(format!("{}:/cfg:ro", cfg.display()))
            .arg("-v")
            .arg(format!("{}:/roots:ro", roots.display()))
            .arg("-v")
            .arg(format!("{}:/sock", sock.display()))
            .arg(image())
            .args(["-c", "/cfg/envoy.yaml", "--disable-hot-restart"])
            .args(["--base-id", &base_id.to_string()])
            .args([
                "--concurrency",
                &mounts.concurrency.to_string(),
                "-l",
                "warning",
            ])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "docker run failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(this)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Host path of the admin pipe (`/sock/admin.sock` inside the container).
    pub fn admin_socket(&self) -> PathBuf {
        self.dir.join("sock").join("admin.sock")
    }

    pub fn logs(&self) -> String {
        let out = Command::new("docker").args(["logs", &self.name]).output();
        match out {
            Ok(o) => format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
            Err(e) => format!("docker logs: {e}"),
        }
    }

    pub fn is_running(&self) -> bool {
        Command::new("docker")
            .args(["inspect", "-f", "{{.State.Running}}", &self.name])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
            .unwrap_or(false)
    }

    /// `docker inspect -f <go template>`.
    pub fn inspect(&self, format: &str) -> String {
        let o = Command::new("docker")
            .args(["inspect", "-f", format, &self.name])
            .output()
            .expect("docker inspect");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// GET on the admin pipe (body only, de-chunked). Needs a config rendered with
    /// [`Overrides::for_ports`] (mode 0666); the production 0600 pipe is owned
    /// by uid 65532 and is not readable from the test.
    pub fn admin_get(&self, path: &str) -> std::io::Result<String> {
        let mut s = std::os::unix::net::UnixStream::connect(self.admin_socket())?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nhost: admin\r\nconnection: close\r\n\r\n"
        )?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw)?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| i + 4)
            .unwrap_or(raw.len());
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        let body = &raw[split..];
        if !head.contains("transfer-encoding: chunked") {
            return Ok(String::from_utf8_lossy(body).to_string());
        }
        // De-chunk.
        let (mut out, mut rest) = (Vec::new(), body);
        while let Some(i) = rest.windows(2).position(|w| w == b"\r\n") {
            let n =
                usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).trim(), 16).unwrap_or(0);
            if n == 0 || rest.len() < i + 2 + n {
                break;
            }
            out.extend_from_slice(&rest[i + 2..i + 2 + n]);
            rest = &rest[(i + 2 + n + 2).min(rest.len())..];
        }
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    /// The admin `/stats` text (see [`EnvoyContainer::admin_get`]).
    pub fn exec_stats(&self) -> String {
        self.admin_get("/stats").unwrap_or_default()
    }

    /// `docker pause`: Envoy stops running (no flush, no stream error) while its sockets stay open.
    pub fn pause(&self) {
        let _ = Command::new("docker").args(["pause", &self.name]).output();
    }

    /// `docker unpause`.
    pub fn unpause(&self) {
        let _ = Command::new("docker")
            .args(["unpause", &self.name])
            .output();
    }

    /// `docker kill` (an abrupt Envoy death: no closing access-log entries).
    pub fn kill(&self) {
        let _ = Command::new("docker").args(["kill", &self.name]).output();
    }
}

impl Drop for EnvoyContainer {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Scripted authz + access-log + health server
// ---------------------------------------------------------------------------

/// One access-log entry as the tests need it. Header values and paths are
/// deliberately not kept (only the slot header).
#[derive(Clone, Debug)]
pub struct AlsRecord {
    pub at: Instant,
    pub stream: u64,
    pub log_type: i32,
    pub flags: Vec<String>,
    pub code: u32,
    pub authority: String,
    pub slot: Option<String>,
    /// The logged `x-kubeclaw-slot` request header (empty in practice: see `SLOT_CARRIER`).
    pub slot_header: Option<String>,
    pub req_bytes: u64,
    pub resp_bytes: u64,
    pub request_id: String,
    /// `time_to_first_downstream_tx_byte` is set (the response head went to the client).
    pub first_downstream_tx: bool,
    /// `upstream_remote_address` is set (an upstream host was selected).
    pub upstream_remote: bool,
    /// `time_to_first_upstream_tx_byte` / `time_to_first_upstream_rx_byte` are set.
    pub first_upstream_tx: bool,
    pub first_upstream_rx: bool,
    /// The response code details (a local reply or `via_upstream`).
    pub code_details: String,
}

fn flag_names(f: &ResponseFlags) -> Vec<String> {
    let table: [(bool, &str); 27] = [
        (f.failed_local_healthcheck, "LH"),
        (f.no_healthy_upstream, "UH"),
        (f.upstream_request_timeout, "UT"),
        (f.local_reset, "LR"),
        (f.upstream_remote_reset, "UR"),
        (f.upstream_connection_failure, "UF"),
        (f.upstream_connection_termination, "UC"),
        (f.upstream_overflow, "UO"),
        (f.no_route_found, "NR"),
        (f.delay_injected, "DI"),
        (f.fault_injected, "FI"),
        (f.rate_limited, "RL"),
        (f.unauthorized_details.is_some(), "UAEX"),
        (f.rate_limit_service_error, "RLSE"),
        (f.downstream_connection_termination, "DC"),
        (f.upstream_retry_limit_exceeded, "URX"),
        (f.stream_idle_timeout, "SI"),
        (f.invalid_envoy_request_headers, "IH"),
        (f.downstream_protocol_error, "DPE"),
        (f.upstream_max_stream_duration_reached, "UMSDR"),
        (f.response_from_cache_filter, "RFCF"),
        (f.no_filter_config_found, "NFCF"),
        (f.duration_timeout, "DT"),
        (f.upstream_protocol_error, "UPE"),
        (f.no_cluster_found, "NC"),
        (f.overload_manager, "OM"),
        (f.dns_resolution_failure, "DF"),
    ];
    let mut v: Vec<String> = table
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| (*n).to_string())
        .collect();
    if f.downstream_remote_reset {
        v.push("DR".into());
    }
    v
}

pub type CheckHandler = Arc<dyn Fn(&CheckRequest) -> CheckResponse + Send + Sync>;

struct Shared {
    handler: CheckHandler,
    /// Each `Check` waits this long (asynchronously) before it answers.
    delay: Duration,
    inflight: AtomicUsize,
    peak: AtomicUsize,
    requests: Mutex<Vec<CheckRequest>>,
    records: Mutex<Vec<AlsRecord>>,
    streams: AtomicU64,
    stream_errors: AtomicUsize,
    stream_ends: AtomicUsize,
}

struct AuthzSvc(Arc<Shared>);

#[tonic::async_trait]
impl Authorization for AuthzSvc {
    async fn check(&self, r: Request<CheckRequest>) -> Result<Response<CheckResponse>, Status> {
        let req = r.into_inner();
        let now = self.0.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.peak.fetch_max(now, Ordering::SeqCst);
        if !self.0.delay.is_zero() {
            tokio::time::sleep(self.0.delay).await;
        }
        let resp = (self.0.handler)(&req);
        self.0.requests.lock().unwrap().push(req);
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
        Ok(Response::new(resp))
    }
}

struct AlsSvc(Arc<Shared>);

fn slot_of(e: &super::api::envoy::data::accesslog::v3::HttpAccessLogEntry) -> Option<String> {
    match SLOT_CARRIER {
        SlotCarrier::Header => e
            .request
            .as_ref()
            .and_then(|r| r.request_headers.get("x-kubeclaw-slot"))
            .cloned(),
        SlotCarrier::DynamicMetadata => e
            .common_properties
            .as_ref()
            .and_then(|c| c.metadata.as_ref())
            .and_then(|m| m.filter_metadata.get(SLOT_METADATA_NAMESPACE))
            .and_then(|s| s.fields.get("slot"))
            .and_then(|v| match &v.kind {
                Some(prost_types::value::Kind::StringValue(s)) => Some(s.clone()),
                _ => None,
            }),
    }
}

#[tonic::async_trait]
impl AccessLogService for AlsSvc {
    async fn stream_access_logs(
        &self,
        r: Request<Streaming<StreamAccessLogsMessage>>,
    ) -> Result<Response<StreamAccessLogsResponse>, Status> {
        let id = self.0.streams.fetch_add(1, Ordering::SeqCst);
        let mut s = r.into_inner();
        loop {
            let m = match s.message().await {
                Ok(Some(m)) => m,
                Ok(None) => {
                    self.0.stream_ends.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Err(_) => {
                    self.0.stream_errors.fetch_add(1, Ordering::SeqCst);
                    break;
                }
            };
            let Some(LogEntries::HttpLogs(h)) = m.log_entries else {
                continue;
            };
            let mut recs = self.0.records.lock().unwrap();
            for e in &h.log_entry {
                let c = e.common_properties.clone().unwrap_or_default();
                let req = e.request.clone().unwrap_or_default();
                let resp = e.response.clone().unwrap_or_default();
                recs.push(AlsRecord {
                    at: Instant::now(),
                    stream: id,
                    log_type: c.access_log_type,
                    flags: c
                        .response_flags
                        .as_ref()
                        .map(flag_names)
                        .unwrap_or_default(),
                    code: resp.response_code.unwrap_or(0),
                    authority: req.authority.clone(),
                    slot: slot_of(e),
                    slot_header: e
                        .request
                        .as_ref()
                        .and_then(|r| r.request_headers.get("x-kubeclaw-slot"))
                        .cloned(),
                    req_bytes: req.request_body_bytes,
                    resp_bytes: resp.response_body_bytes,
                    request_id: req.request_id.clone(),
                    first_downstream_tx: c.time_to_first_downstream_tx_byte.is_some(),
                    upstream_remote: c.upstream_remote_address.is_some(),
                    first_upstream_tx: c.time_to_first_upstream_tx_byte.is_some(),
                    first_upstream_rx: c.time_to_first_upstream_rx_byte.is_some(),
                    code_details: resp.response_code_details.clone(),
                });
            }
        }
        Ok(Response::new(StreamAccessLogsResponse {}))
    }
}

/// A tonic server on `127.0.0.1:<port>` implementing ext_authz, the access-log
/// service and `grpc.health.v1`, on its OWN runtime so `stop()` drops every
/// connection (including Envoy's long-lived access-log stream) at once.
pub struct ScriptedAuthz {
    shared: Arc<Shared>,
    rt: Option<tokio::runtime::Runtime>,
}

impl ScriptedAuthz {
    pub fn new(port: u16, handler: CheckHandler) -> ScriptedAuthz {
        Self::with_delay(port, handler, Duration::ZERO)
    }

    /// Like [`ScriptedAuthz::new`], but every `Check` waits `delay` (without blocking a worker thread) before it
    /// answers; [`ScriptedAuthz::peak_inflight`] reads the highest number of `Check`s waiting at once.
    pub fn with_delay(port: u16, handler: CheckHandler, delay: Duration) -> ScriptedAuthz {
        let shared = Arc::new(Shared {
            handler,
            delay,
            inflight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            streams: AtomicU64::new(0),
            stream_errors: AtomicUsize::new(0),
            stream_ends: AtomicUsize::new(0),
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("authz runtime");
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let (mut reporter, health) = tonic_health::server::health_reporter();
        let s2 = shared.clone();
        // Bind before returning so the caller can rely on the port being open.
        let listener = {
            let l = std::net::TcpListener::bind(addr).expect("bind authz");
            l.set_nonblocking(true).expect("nonblocking");
            l
        };
        rt.spawn(async move {
            reporter
                .set_service_status("", tonic_health::ServingStatus::Serving)
                .await;
            let incoming = tokio_stream_from(listener);
            let _ = tonic::transport::Server::builder()
                .add_service(health)
                .add_service(AuthorizationServer::new(AuthzSvc(s2.clone())))
                .add_service(AccessLogServiceServer::new(AlsSvc(s2)))
                .serve_with_incoming(incoming)
                .await;
        });
        ScriptedAuthz {
            shared,
            rt: Some(rt),
        }
    }

    /// The highest number of `Check` calls in progress at once.
    pub fn peak_inflight(&self) -> usize {
        self.shared.peak.load(Ordering::SeqCst)
    }

    pub fn als(&self) -> Vec<AlsRecord> {
        self.shared.records.lock().unwrap().clone()
    }

    /// Every `CheckRequest` received so far (test-only; never format these with `{:?}`).
    pub fn requests(&self) -> Vec<CheckRequest> {
        self.shared.requests.lock().unwrap().clone()
    }

    pub fn als_stream_errors(&self) -> usize {
        self.shared.stream_errors.load(Ordering::SeqCst)
    }

    /// Kills the server and every open connection (idempotent).
    pub fn stop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for ScriptedAuthz {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `TcpListener` as a stream of accepted connections (tonic's `serve_with_incoming`).
fn tokio_stream_from(
    l: std::net::TcpListener,
) -> impl futures_util::Stream<Item = std::io::Result<tokio::net::TcpStream>> {
    let l = tokio::net::TcpListener::from_std(l).expect("from_std");
    futures_util::stream::unfold(l, |l| async move {
        let r = l.accept().await.map(|(s, _)| s);
        Some((r, l))
    })
}

// ---------------------------------------------------------------------------
// Response builders (the spike's ok()/deny())
// ---------------------------------------------------------------------------

/// `append_action = OVERWRITE_IF_EXISTS_OR_ADD`.
pub fn hv(k: &str, v: &str) -> HeaderValueOption {
    HeaderValueOption {
        header: Some(HeaderValue {
            key: k.into(),
            value: v.into(),
            raw_value: vec![],
        }),
        append_action: 2,
        ..Default::default()
    }
}

/// An Allow: `headers` set with overwrite, `remove` removed, and optionally
/// `x-kubeclaw-slot` also carried as dynamic metadata field `slot`
/// (the `SLOT_CARRIER` fallback; ext_authz files it under `SLOT_METADATA_NAMESPACE`).
pub fn ok_response(headers: &[(&str, &str)], remove: &[&str]) -> CheckResponse {
    let mut meta = None;
    if let Some((_, slot)) = headers.iter().find(|(k, _)| *k == "x-kubeclaw-slot") {
        let mut fields = BTreeMap::new();
        fields.insert(
            "slot".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue((*slot).into())),
            },
        );
        meta = Some(prost_types::Struct { fields });
    }
    CheckResponse {
        status: Some(RpcStatus {
            code: 0,
            message: String::new(),
            details: vec![],
        }),
        dynamic_metadata: meta,
        http_response: Some(HttpResponse::OkResponse(OkHttpResponse {
            headers: headers.iter().map(|(k, v)| hv(k, v)).collect(),
            headers_to_remove: remove.iter().map(|s| (*s).to_string()).collect(),
            ..Default::default()
        })),
    }
}

/// A Deny with status `code`, `headers` and `body`.
pub fn deny_response(code: i32, headers: &[(&str, &str)], body: &str) -> CheckResponse {
    CheckResponse {
        status: Some(RpcStatus {
            code: 7,
            message: "denied".into(),
            details: vec![],
        }),
        dynamic_metadata: None,
        http_response: Some(HttpResponse::DeniedResponse(DeniedHttpResponse {
            status: Some(super::api::envoy::r#type::v3::HttpStatus { code }),
            headers: headers.iter().map(|(k, v)| hv(k, v)).collect(),
            body: body.into(),
        })),
    }
}

/// Polls `f` until it returns `Some` or the deadline passes.
pub async fn eventually<T>(what: &str, deadline: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + deadline;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Access-log wire recorder (conformance: the stamped-credential scan)
// ---------------------------------------------------------------------------

static ALS_WIRE: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());

/// Called by the access-log consumer for every entry it receives: keeps the entry's protobuf bytes so a test can scan
/// what crossed the loopback gRPC stream. Never formatted, never printed.
pub fn record_als_entry(entry: &super::api::envoy::data::accesslog::v3::HttpAccessLogEntry) {
    use prost::Message;
    ALS_WIRE.lock().unwrap().push(entry.encode_to_vec());
}

/// Every permit the broker holds now across the tunnel, WebSocket and public CONNECT caps (one per open slot).
pub fn held_permits(state: &crate::proxy::AppState) -> usize {
    state.tunnel_concurrency.total_held()
        + state.ws_concurrency.total_held()
        + state.public_connect_concurrency.total_held()
}

/// Forgets every recorded entry (a plane start does this).
pub fn clear_als_wire() {
    ALS_WIRE.lock().unwrap().clear();
}

/// The recorded entries, each as its protobuf bytes.
pub fn als_wire() -> Vec<Vec<u8>> {
    ALS_WIRE.lock().unwrap().clone()
}

/// What a carried-item test reads of a recorded access-log entry.
#[derive(Clone, Debug)]
pub struct AlsSummary {
    pub route_name: String,
    pub response_code: u32,
    pub response_code_details: String,
    /// The request path as the entry holds it (test memory only; never printed by the harness).
    pub path: String,
}

/// The recorded entries, decoded.
pub fn als_summaries() -> Vec<AlsSummary> {
    use super::api::envoy::data::accesslog::v3::HttpAccessLogEntry;
    use prost::Message;
    als_wire()
        .iter()
        .filter_map(|b| HttpAccessLogEntry::decode(b.as_slice()).ok())
        .map(|e| AlsSummary {
            route_name: e
                .common_properties
                .as_ref()
                .map(|c| c.route_name.clone())
                .unwrap_or_default(),
            response_code: e
                .response
                .as_ref()
                .and_then(|r| r.response_code)
                .unwrap_or(0),
            response_code_details: e
                .response
                .as_ref()
                .map(|r| r.response_code_details.clone())
                .unwrap_or_default(),
            path: e.request.map(|r| r.path).unwrap_or_default(),
        })
        .collect()
}

/// How many recorded periodic access-log entries belong to a request whose authority contains `needle` and
/// carry no response code yet: a stream still dialling (the flush fires before the tunnel is up).
pub fn pending_periodic_count(wire: &[Vec<u8>], needle: &str) -> usize {
    use super::api::envoy::data::accesslog::v3::{AccessLogType, HttpAccessLogEntry};
    use prost::Message;
    wire.iter()
        .filter_map(|b| HttpAccessLogEntry::decode(b.as_slice()).ok())
        .filter(|e| {
            let periodic = e
                .common_properties
                .as_ref()
                .is_some_and(|c| c.access_log_type == AccessLogType::DownstreamPeriodic as i32);
            let no_code = e
                .response
                .as_ref()
                .and_then(|r| r.response_code)
                .is_none_or(|c| c == 0);
            let named = e
                .request
                .as_ref()
                .is_some_and(|r| r.authority.contains(needle));
            periodic && no_code && named
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ports of one start never collide with each other (B-I3): every reservation is held until every port is
    /// drawn. (A collision of independent bind-and-release draws is a matter of chance, so this repeats.)
    #[test]
    fn the_ports_of_one_instance_are_distinct() {
        for _ in 0..300 {
            let p = Ports::new();
            let all = [
                p.http,
                p.proxy,
                p.stats,
                p.health,
                p.authz,
                p.router,
                p.broker_health,
            ];
            let set: std::collections::HashSet<u16> = all.into_iter().collect();
            assert_eq!(set.len(), all.len(), "{all:?}");
        }
        let many = reserve_ports::<64>();
        let set: std::collections::HashSet<u16> = many.iter().map(|r| r.port).collect();
        assert_eq!(set.len(), 64);
    }

    /// A reserved port refuses connections, is never handed out by a bind to port 0, and is still bindable by the
    /// child it is meant for.
    #[test]
    fn a_reserved_port_is_kept_for_an_explicit_bind() {
        let r = reserve_port();
        let addr = SocketAddr::from(([127, 0, 0, 1], r.port));
        assert!(std::net::TcpStream::connect(addr).is_err());
        let others: Vec<std::net::TcpListener> = (0..2000)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        assert!(others
            .iter()
            .all(|l| l.local_addr().unwrap().port() != r.port));
        let child = std::net::TcpListener::bind(addr).expect("the explicit bind succeeds");
        std::net::TcpStream::connect(addr).expect("and listens");
        drop(child);
    }
}

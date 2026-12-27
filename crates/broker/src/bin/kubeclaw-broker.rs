use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::proxy::{build_router, AppState, FileSecretStore};
use kubeclaw_broker::secrets::RoutedSecretStore;
use kubeclaw_broker::secrets::{parse_cache_ttl, validate_catalog_secret_refs};
use kubeclaw_broker::{CachedSecretStore, Catalog, KeyRing, SecretBackendKind, SecretStore};

/// Where the broker's signing/verification keys live. Hardcoded, not an env
/// var, for the same reason the bind address below is hardcoded: this file
/// holds the only plaintext private key in the system.
const KEYRING_PATH: &str = "/etc/kubeclaw/keyring.json";

/// Parses `KUBECLAW_INTERNAL_RANGES` (comma-separated IPv4 CIDRs, e.g.
/// `"10.244.0.0/16,10.96.0.0/12"`). An unset or empty env var parses to an
/// empty `Vec` -- `Catalog::validate_ranges` is what turns "empty and a
/// Range entry exists" into a hard startup failure; this function's job is
/// only to parse whatever string it's given.
fn parse_internal_ranges(raw: &str) -> anyhow::Result<Vec<ipnet::Ipv4Net>> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<ipnet::Ipv4Net>().map_err(|e| {
                anyhow::anyhow!("KUBECLAW_INTERNAL_RANGES: '{s}' is not a valid IPv4 CIDR: {e}")
            })
        })
        .collect()
}

/// Resolves `KUBERNETES_SERVICE_HOST` into the API server address `spec E6`
/// says the broker "always denies" -- three cases, not two:
/// - unset -> `Ok(None)` (nothing declared; the operator's own
///   `KUBECLAW_INTERNAL_RANGES` is the only protection);
/// - set and a valid IPv4 literal -> `Ok(Some(addr))`;
/// - **set but not a valid IPv4 literal** (a hostname, an IPv6 literal on a
///   dual-stack or IPv6 cluster, garbage) -> refuses to start, but *only*
///   when something needs the address (`must_resolve`): the catalog has at
///   least one `Range` entry to protect, OR dynamic services are active
///   (a non-file secret backend or a boundary policy; user-chosen hosts
///   must never reach the API server). A host-only catalog on the file
///   backend with no policy has nothing this value would gate, so it must
///   still start, mirroring `Catalog::validate_ranges`'s own early return.
///
/// Fails closed rather than collapsing the third case into the first via
/// `.ok()`: a present-but-unparseable value is not "nothing declared", and
/// silently treating it that way would drop the API server out of the
/// deny-list this feature exists to enforce -- the same fail-open shape
/// `KUBECLAW_INTERNAL_RANGES` is deliberately hardened against a few lines
/// away in `Catalog::validate_ranges`. The error names both the offending
/// value and the remedy, since this is likely an operator's first
/// encounter with this feature's IPv4-only scope (spec E7).
/// Dynamic (user-chosen) destinations exist when the secret backend is not `file` or a boundary policy is present (the same
/// condition `require_internal_ranges` uses).
fn dynamic_services_active(backend: &str, policy_present: bool) -> bool {
    backend != "file" || policy_present
}

/// Whether `KUBERNETES_SERVICE_HOST` must parse as an IPv4 address (so the API server is in the deny-list): the catalog needs
/// declared internal ranges (a Range, public or tcp entry) or dynamic services are active. One predicate, so a
/// public-only catalog cannot silently skip the API-server address.
fn api_server_must_resolve(catalog: &Catalog, backend: &str, policy_present: bool) -> bool {
    catalog.needs_internal_ranges() || dynamic_services_active(backend, policy_present)
}

fn resolve_api_server(
    raw: Option<String>,
    must_resolve: bool,
) -> anyhow::Result<Option<std::net::Ipv4Addr>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw.parse::<std::net::Ipv4Addr>() {
        Ok(addr) => Ok(Some(addr)),
        Err(_) if !must_resolve => Ok(None),
        Err(_) => anyhow::bail!(
            "KUBERNETES_SERVICE_HOST is set to '{raw}', which is not an IPv4 address (this \
             feature is IPv4-only). Add the API server's address range to \
             KUBECLAW_INTERNAL_RANGES explicitly, or unset KUBERNETES_SERVICE_HOST."
        ),
    }
}

/// Reads an optional env var. Unset is `Ok(None)`; a value that is not valid UTF-8 is an error, never "unset" (which
/// would silently select the default backend).
fn env_opt(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} is set but is not valid UTF-8")
        }
    }
}

/// The legacy secrets directory store: static catalog `Secret`/`file` credentials are served from it on EVERY backend.
fn file_store(secrets_dir: &str) -> FileSecretStore {
    FileSecretStore {
        base_dir: PathBuf::from(secrets_dir),
    }
}

/// Builds the process's secret store for `kind`, wrapped in the TTL cache (which caches nothing for the file backend:
/// file values are never cacheable). Each backend task replaces its own arm below; until it lands the arm refuses to
/// start rather than falling back to another backend.
async fn build_secret_store(
    kind: SecretBackendKind,
    secrets_dir: &str,
    cache_ttl: Duration,
) -> anyhow::Result<Arc<dyn SecretStore>> {
    match kind {
        SecretBackendKind::File => Ok(Arc::new(CachedSecretStore::new(
            file_store(secrets_dir),
            cache_ttl,
        ))),
        // --- Task 2: kubernetes backend ---
        SecretBackendKind::Kubernetes => {
            let store =
                kubeclaw_broker::secrets::kubernetes::KubernetesSecretStore::connect().await?;
            println!(
                "kubeclaw-broker: secret backend kubernetes (managed namespace {}, external namespace {})",
                store.namespaces().managed,
                store.namespaces().external
            );
            Ok(Arc::new(CachedSecretStore::new(
                RoutedSecretStore::new(file_store(secrets_dir), store),
                cache_ttl,
            )))
        }
        // --- end Task 2 ---
        // --- Task 3: vault backend ---
        SecretBackendKind::Vault => {
            let cfg = kubeclaw_broker::secrets::vault::VaultConfig::from_env()?;
            let store = kubeclaw_broker::secrets::vault::VaultSecretStore::new(cfg)?;
            println!("kubeclaw-broker: secret backend {}", store.describe());
            Ok(Arc::new(CachedSecretStore::new(
                RoutedSecretStore::new(file_store(secrets_dir), store),
                cache_ttl,
            )))
        } // --- end Task 3 ---
    }
}

/// The broker's one and only outbound `reqwest::Client`, built the same way
/// in `main()` and in the mutation tests below so those tests exercise the
/// real construction rather than a copy of it that could drift out of
/// sync. Delegates the actual `.redirect(Policy::none())`/`.no_proxy()`
/// settings (spec E14) to `kubeclaw_broker::proxy::hardened_client_builder_pinned`,
/// the one place those two settings are defined -- shared with
/// `tests/proxy.rs`'s `spawn_broker`, which builds its own client starting
/// from the same function.
#[cfg(test)]
fn build_http_client(
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> reqwest::Result<reqwest::Client> {
    build_pinned_http_client(internal_ranges, api_server).map(|(client, _)| client)
}

/// [`build_http_client`] and the `PinnedResolver` the client resolves through, which `AppState.static_pins` must hold.
fn build_pinned_http_client(
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> reqwest::Result<(
    reqwest::Client,
    Arc<kubeclaw_broker::decision::PinnedResolver>,
)> {
    let (builder, pins) =
        kubeclaw_broker::proxy::hardened_client_builder_pinned(internal_ranges, api_server);
    Ok((builder.build()?, pins))
}

/// Starts the egress-event reporter and says whether it is on (spec cycle E1).
fn start_egress_reporting(catalog: &Catalog, keyring: &KeyRing) -> anyhow::Result<()> {
    let url = env_opt("KUBECLAW_EGRESS_REPORT_URL")?;
    match kubeclaw_broker::egress_report::start(url.as_deref(), &catalog.entries, keyring)? {
        Some(url) => println!("kubeclaw-broker: egress events reported to {url}"),
        None => println!("kubeclaw-broker: egress event reporting is off"),
    }
    Ok(())
}

/// Builds the job gate from `KUBECLAW_BROKER_POD_BINDING`, `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS` and the catalog's
/// gateway entry, and says what it chose.
fn start_job_gate(catalog: &Catalog, keyring: &KeyRing) -> anyhow::Result<Arc<kubeclaw_broker::decision::JobGate>> {
    let mode = env_opt("KUBECLAW_BROKER_POD_BINDING")?;
    let grace = env_opt("KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS")?;
    let (gate, lines) = kubeclaw_broker::decision::job::startup(mode.as_deref(), grace.as_deref(), &catalog.entries, keyring)?;
    for line in lines {
        eprintln!("kubeclaw-broker: {line}");
    }
    Ok(Arc::new(gate))
}

/// The future serving the data plane, listeners already bound: the Rust plane's 8443 (`BrokerService` over `router`),
/// or, when `envoy_binds` is `Some`, the Envoy plane's loopback services (`envoy::serve::run`), which binds no 8443.
async fn serve_data_plane(
    envoy_binds: Option<kubeclaw_broker::envoy::config::EnvoyBinds>,
    state: Arc<AppState>,
    router: axum::Router,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
) -> anyhow::Result<std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>> {
    if let Some(binds) = envoy_binds {
        return Ok(Box::pin(async move {
            kubeclaw_broker::envoy::serve::run(state, shutdown, binds)
                .await
                .map_err(|e| std::io::Error::other(format!("{e:#}")))
        }));
    }
    // Same test-only override rationale as KUBECLAW_KEYRING_PATH above; also
    // test-only: KUBECLAW_DRAIN_DEADLINE_SECS (see `shutdown::drain_deadline`).
    //
    // The health listener is bound first, on its own port, so a full connection cap on 8443 can never fail a
    // kubelet probe; it answers 200 only once 8443 is bound.
    let health_addr = kubeclaw_broker::envoy::config::health_bind_from_env()?;
    let health = tokio::net::TcpListener::bind(health_addr).await.map_err(|e| {
        anyhow::anyhow!("binding the health listener on {health_addr} (KUBECLAW_BROKER_HEALTH_BIND): {e}")
    })?;
    let bind = std::env::var("KUBECLAW_BROKER_BIND").unwrap_or_else(|_| "0.0.0.0:8443".to_string());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    println!("kubeclaw-broker listening on {bind}");
    println!("kubeclaw-broker health listener on {}", health.local_addr()?);
    // 8443 is bound above, so the health listener is ready from its first request.
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let health_serve = kubeclaw_broker::envoy::serve::serve_http(
        health,
        kubeclaw_broker::envoy::serve::health_router(ready),
        shutdown.clone(),
    );
    // `BrokerService` (not `build_router` directly) is what is served: it branches CONNECT and WebSocket upgrades
    // off before axum's `Router` sees the request. `serve::run` is the accept loop: header and idle deadlines and the
    // connection cap (`Limits`), the socket's own peer address on every request, h1 and h2c.
    //
    // Graceful shutdown (handler installed at the top of `main`): stop accepting and let in-flight HTTP
    // request/response exchanges finish, bounded by `DRAIN_DEADLINE`. Upgraded CONNECT tunnels / WebSocket
    // sessions (detached copy tasks) and streams still open at the deadline are severed at process exit, by
    // design -- and that is exit 0.
    let serve = kubeclaw_broker::serve::run(
        listener,
        state,
        router,
        std::sync::Arc::new(kubeclaw_broker::Limits::default()),
        shutdown,
    );
    Ok(Box::pin(async move {
        // Either listener ending with an error ends the other, as everywhere else in the process.
        tokio::try_join!(serve, async { health_serve.await.map_err(|e| std::io::Error::other(format!("{e:#}"))) })
            .map(|_| ())
    }))
}


#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    if let Some(cmd) = args.next() {
        if cmd == "init-keyring" {
            let path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: kubeclaw-broker init-keyring <path>"))?;
            return init_keyring(Path::new(&path));
        }
        if cmd == "write-roots" {
            let path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: kubeclaw-broker write-roots <path>"))?;
            return kubeclaw_broker::envoy::serve::write_roots(Path::new(&path));
        }
        anyhow::bail!("unknown subcommand: {cmd}");
    }
    // KUBECLAW_BROKER_DATA_PLANE: `Some` selects the Envoy plane (loopback binds validated here, before any other work).
    let envoy_binds = kubeclaw_broker::envoy::config::from_env()?;

    // Installed before any startup work so a SIGTERM during startup is not
    // lost (the subcommand branch above is a short one-shot and exempt). The
    // serve below sees an already-fired shutdown and returns at once.
    let shutdown = kubeclaw_broker::shutdown::install_signal_handler()?;

    let catalog_path = std::env::var("KUBECLAW_CATALOG_PATH")
        .unwrap_or_else(|_| "/etc/kubeclaw/catalog.json".to_string());
    let secrets_dir = std::env::var("KUBECLAW_SECRETS_DIR")
        .unwrap_or_else(|_| "/var/run/secrets/kubeclaw".to_string());

    let raw = std::fs::read_to_string(&catalog_path)
        .map_err(|e| anyhow::anyhow!("reading catalog at {catalog_path}: {e}"))?;
    let json: serde_json::Value = serde_json::from_str(&raw)?;
    let catalog = Catalog::from_json(&json)?;
    // Fails closed before anything else happens: a malformed k8s/vault ref in the catalog is an operator error that
    // should stop the broker, not surface as a per-request 502 later.
    validate_catalog_secret_refs(&catalog)?;
    // --- Task 5 (secret backends): the dynamic route owns the `/s/` prefix ---
    kubeclaw_broker::dynamic::reject_reserved_catalog_ids(&catalog)?;

    // Read before the API server is resolved: whether dynamic services are active decides how strictly
    // KUBERNETES_SERVICE_HOST must parse (M8).
    let backend = SecretBackendKind::parse(env_opt("KUBECLAW_SECRET_BACKEND")?.as_deref())?;
    let policy_path = env_opt("KUBECLAW_SERVICE_POLICY_PATH")?.map(PathBuf::from);
    let policy = kubeclaw_broker::dynamic::load_policy_if_present(policy_path.as_deref())?;
    let internal_ranges =
        parse_internal_ranges(&std::env::var("KUBECLAW_INTERNAL_RANGES").unwrap_or_default())?;
    // spec E6: the broker always denies its own API server address, read
    // from the well-known in-cluster env var -- not a setting an operator
    // configures separately. `Catalog::needs_internal_ranges` (Range, public or tcp;
    // not a hand-copied `matches!` here) determines whether a present-but-
    // unparseable value is a hard startup error -- see `resolve_api_server`
    // and `Catalog::needs_internal_ranges`'s doc for why this must be the same
    // predicate `validate_ranges` uses, not an independently typed copy.
    let api_server = resolve_api_server(
        std::env::var("KUBERNETES_SERVICE_HOST").ok(),
        api_server_must_resolve(&catalog, &backend.to_string(), policy.is_some()),
    )?;
    // Validated once here (fails closed before anything else happens if a
    // Range entry overlaps the deny-list or KUBECLAW_INTERNAL_RANGES is
    // missing) so the startup log below only ever names ranges that were
    // actually accepted -- never one printed just before the process goes
    // on to refuse to start over it. `into_servable` re-runs this same
    // check (it's the only way to get a `ServableCatalog` at all -- Ruling
    // 1 in catalog.rs -- so this doesn't weaken that guarantee, it's just
    // called once ahead of time for the log ordering).
    catalog.validate_ranges(&internal_ranges, api_server)?;

    // Spec E10: the broker has no RBAC to read its own NetworkPolicy, so it
    // logs each accepted range once at startup -- the one fact an operator
    // needs to compare against broker-egress by hand.
    for entry in &catalog.entries {
        if let kubeclaw_broker::Destination::Range { cidr, ports } = &entry.destination {
            println!(
                "kubeclaw-broker: accepted range for entry '{}': {cidr} ports={ports:?}",
                entry.id
            );
        }
        if let Some(line) = kubeclaw_broker::public::accepted_line(entry) {
            println!("{line}");
        }
        if let Some(line) = kubeclaw_broker::public::any_public_warning(entry) {
            eprintln!("{line}");
        }
    }

    // Public egress builds its per-entry clients from the validated catalog; `into_servable` consumes it, so clone first.
    let public_catalog = catalog.clone();
    if envoy_binds.is_some() {
        kubeclaw_broker::envoy::serve::warn_body_positions(&public_catalog.entries);
    }
    let catalog = catalog.into_servable(&internal_ranges, api_server)?;

    // Load, never generate — see the step's prose above for why a fallback
    // here would be worse than crashing.
    // Overridable only so integration tests can run the real binary without
    // root-owned /etc paths; the manifest never sets it.
    let keyring_path =
        std::env::var("KUBECLAW_KEYRING_PATH").unwrap_or_else(|_| KEYRING_PATH.to_string());
    let keyring = KeyRing::load(Path::new(&keyring_path)).map_err(|e| {
        anyhow::anyhow!(
            "loading keyring at {keyring_path}: {e} — run `kubeclaw-broker init-keyring {keyring_path}` \
             and mount it as a Secret at mode 0400, then restart"
        )
    })?;

    // Cycle E1: denied/failed attempts are reported to the coordinator (KUBECLAW_EGRESS_REPORT_URL; unset derives it from the
    // `kubeclaw-gateway` catalog entry, empty turns reporting off). The stderr audit lines are written either way.
    start_egress_reporting(&public_catalog, &keyring)?;
    let job_gate = start_job_gate(&public_catalog, &keyring)?;

    let cache_ttl = parse_cache_ttl(env_opt("KUBECLAW_SECRET_CACHE_SECONDS")?.as_deref())?;
    let secrets = build_secret_store(backend, &secrets_dir, cache_ttl).await?;
    println!(
        "kubeclaw-broker: secret backend={backend} cache_seconds={}",
        cache_ttl.as_secs()
    );
    // --- Task 5 (secret backends): dynamic services, spec section 4.4 ---
    kubeclaw_broker::dynamic::require_internal_ranges(
        &backend.to_string(),
        policy.is_some(),
        internal_ranges.is_empty(),
    )?;
    let dynamic_ca =
        match env_opt("KUBECLAW_DYNAMIC_CA_BUNDLE")? {
            Some(path) => Some(std::fs::read(&path).map_err(|e| {
                anyhow::anyhow!("reading KUBECLAW_DYNAMIC_CA_BUNDLE at {path}: {e}")
            })?),
            None => None,
        };
    println!("{}", kubeclaw_broker::dynamic::describe_policy(policy.as_ref()));
    let dynamic = kubeclaw_broker::DynamicEgress::new(
        policy,
        &internal_ranges,
        api_server,
        dynamic_ca.as_deref(),
        Arc::new(kubeclaw_broker::connect::TokioResolver),
    )?;
    // Public egress (docs/specs/2026-10-24-v2-public-egress.md): one client per `public` catalog entry, trusting the same
    // extra roots as dynamic services (F11). A catalog with no public entry builds an empty map.
    let public = kubeclaw_broker::PublicEgress::new(
        &public_catalog,
        &internal_ranges,
        api_server,
        dynamic_ca.as_deref(),
        Arc::new(kubeclaw_broker::connect::TokioResolver),
    )?;
    // --- end Task 5 ---
    let (http, static_pins) = build_pinned_http_client(&internal_ranges, api_server)?;
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets,
        http,
        static_pins,
        internal_ranges,
        api_server,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::production_client_config(),
        dynamic: Some(Arc::new(dynamic)),
        public: Some(Arc::new(public)),
        job_gate,
    });

    let router = build_router(state.clone());
    // --- Task 4: internal write listener (8444) ---
    // Bound BEFORE the main serve starts so a port clash is a startup error (exit 1), never a
    // silently missing write path. `state.secrets` is the same (cache-wrapped) handle the 8443
    // routes read through, so a write here invalidates what 8443 would serve from cache.
    let internal_bind = std::env::var("KUBECLAW_INTERNAL_LISTEN")
        .unwrap_or_else(|_| kubeclaw_broker::internal::DEFAULT_INTERNAL_LISTEN.to_string());
    let internal_router = kubeclaw_broker::internal::build_internal_router(Arc::new(
        kubeclaw_broker::internal::InternalState::new(
            &state.keyring,
            state.secrets.clone(),
            backend,
        ),
    ));
    let internal_listener = tokio::net::TcpListener::bind(&internal_bind)
        .await
        .map_err(|e| anyhow::anyhow!("binding the internal listener on {internal_bind}: {e}"))?;
    println!("kubeclaw-broker internal listener on {internal_bind}");
    // --- end Task 4 ---
    // Opt-in Prometheus listener (KUBECLAW_BROKER_METRICS_BIND; unset or empty = none). Bound inline like the others, so
    // a bad address or a port clash is a startup error. Only this serving mode starts it: `keyring-init` never reaches here.
    let metrics_listener = match kubeclaw_broker::metrics::parse_bind(env_opt("KUBECLAW_BROKER_METRICS_BIND")?.as_deref())? {
        Some(addr) => {
            let l = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| anyhow::anyhow!("binding the metrics listener on {addr}: {e}"))?;
            println!("kubeclaw-broker metrics listener on {addr}");
            Some(l)
        }
        None => None,
    };
    // Graceful shutdown (handler installed at the top of `main`): stop accepting and let in-flight HTTP
    // request/response exchanges finish, bounded by `DRAIN_DEADLINE` (see `serve_data_plane`).
    let logged = shutdown.clone();
    tokio::spawn(async move {
        logged.wait().await;
        println!("kubeclaw-broker: shutdown signal received; draining");
    });
    let serve = serve_data_plane(envoy_binds, state, router, shutdown.clone()).await?;
    // --- Task 4: serve the internal listener beside 8443, drained by the same shutdown ---
    let serve_internal = axum::serve(internal_listener, internal_router.into_make_service())
        .with_graceful_shutdown(shutdown.clone().wait());
    // The metrics listener is deliberately unsupervised, like the coordinator's: if it later exits with an error that is only
    // logged, so scraping stops but the credential path keeps serving. It drains with the others on shutdown.
    if let Some(l) = metrics_listener {
        let wait = shutdown.clone().wait();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(l, kubeclaw_broker::metrics::router()).with_graceful_shutdown(wait).await {
                eprintln!("kubeclaw-broker: metrics listener stopped: {e}");
            }
        });
    }
    let serve_both = async move {
        // try_join!: if either listener stops with an error the other is dropped and the process exits non-zero,
        // never limping on with half its surface. On shutdown both drain gracefully and finish Ok.
        tokio::try_join!(
            serve,
            std::future::IntoFuture::into_future(serve_internal),
        )
        .map(|_| ())
    };
    // --- end Task 4 ---
    let deadline = kubeclaw_broker::shutdown::drain_deadline();
    match kubeclaw_broker::shutdown::with_deadline(serve_both, shutdown, deadline).await {
        Ok(served) => served?,
        Err(e) => {
            eprintln!("kubeclaw-broker: WARN {e} ({deadline:?}); severing remaining connections")
        }
    }
    println!("kubeclaw-broker: shutdown complete");
    Ok(())
}

/// Operator entry point for producing the file `KEYRING_PATH` expects —
/// there is no other supported way to create one. Sets mode 0400
/// immediately after writing, so there is no window where the private
/// signing key sits in a more permissive file.
fn init_keyring(path: &Path) -> anyhow::Result<()> {
    let ring = KeyRing::generate("k1");
    let json = ring.to_json()?;
    std::fs::write(path, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))?;
    }
    println!(
        "wrote a fresh keyring (active kid \"k1\") to {}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::{ExternalRef, SecretError, SecretLocator};

    #[test]
    fn empty_string_parses_to_no_ranges() {
        assert_eq!(parse_internal_ranges("").unwrap(), vec![]);
    }

    #[test]
    fn parses_a_comma_separated_list() {
        let got = parse_internal_ranges("10.244.0.0/16, 10.96.0.0/12").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].to_string(), "10.244.0.0/16");
        assert_eq!(got[1].to_string(), "10.96.0.0/12");
    }

    #[test]
    fn rejects_a_malformed_entry() {
        let err = parse_internal_ranges("not-a-cidr").unwrap_err();
        assert!(err.to_string().contains("not-a-cidr"));
    }

    #[test]
    fn unset_api_server_resolves_to_none() {
        assert_eq!(resolve_api_server(None, true).unwrap(), None);
        assert_eq!(resolve_api_server(None, false).unwrap(), None);
    }

    #[test]
    fn a_valid_ipv4_api_server_is_denied() {
        // Positive control: a well-formed value is accepted and denied,
        // whether or not a Range entry is present.
        let got = resolve_api_server(Some("10.96.0.1".to_string()), true).unwrap();
        assert_eq!(got, Some("10.96.0.1".parse().unwrap()));
    }

    #[test]
    fn a_hostname_api_server_with_a_range_entry_fails_closed() {
        let err = resolve_api_server(Some("kubernetes.default.svc".to_string()), true)
            .expect_err("a present-but-unparseable KUBERNETES_SERVICE_HOST must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("kubernetes.default.svc"), "{msg}");
        assert!(msg.contains("KUBECLAW_INTERNAL_RANGES"), "{msg}");
        assert!(msg.contains("unset KUBERNETES_SERVICE_HOST"), "{msg}");
    }

    #[test]
    fn an_ipv6_api_server_with_a_range_entry_fails_closed() {
        let err = resolve_api_server(Some("::1".to_string()), true)
            .expect_err("an IPv6 literal must fail closed too -- this feature is IPv4-only");
        assert!(err.to_string().contains("::1"));
    }

    #[test]
    fn dynamic_services_make_an_unparseable_api_server_fatal_even_without_range_entries() {
        assert!(dynamic_services_active("vault", false));
        assert!(dynamic_services_active("kubernetes", false));
        assert!(dynamic_services_active("file", true));
        assert!(!dynamic_services_active("file", false));
        // Host-only catalog (no Range entries) but dynamic services active: must_resolve is true.
        let must = false || dynamic_services_active("kubernetes", false);
        let err = resolve_api_server(Some("kubernetes.default.svc".to_string()), must).expect_err(
            "a non-IPv4 KUBERNETES_SERVICE_HOST must fail closed when dynamic services are active",
        );
        assert!(err.to_string().contains("kubernetes.default.svc"));
        assert_eq!(
            resolve_api_server(
                Some("kubernetes.default.svc".to_string()),
                dynamic_services_active("file", false)
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn an_unparseable_api_server_with_a_host_only_catalog_still_starts() {
        // Control for the two tests above: the same unparseable value is
        // fine when there's no Range entry for it to protect -- mirrors
        // Catalog::validate_ranges's own early return for a Host-only
        // catalog.
        assert_eq!(
            resolve_api_server(Some("kubernetes.default.svc".to_string()), false).unwrap(),
            None
        );
    }

    /// `std::env::set_var`/`remove_var` are process-global, and Rust runs
    /// `#[test]`s in this binary concurrently by default. This is the only
    /// test in this module that touches an env var, but the lock (same
    /// idiom as `crates/coordinator/src/config.rs`) still guards against a
    /// future test added here racing it -- and its scope is the smallest
    /// this test can make it: held only across `set_var`/`build`/
    /// `remove_var`, released before the `.await`, since clippy correctly
    /// flags a `std::sync::MutexGuard` held across an await point as a
    /// stall-everyone-else hazard (and it isn't needed there: once the
    /// client is built with `.no_proxy()`, its later request behavior
    /// doesn't depend on `HTTP_PROXY` still being set).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Spec E14, `no_proxy` half: `HTTP_PROXY` in the broker's environment
    /// must never redirect an outbound request to that proxy -- the
    /// address that gets dialed must be the one the broker itself checked
    /// against the deny-list, not whatever a proxy env var names. Proof:
    /// point `HTTP_PROXY` at an address nothing listens on (so a request
    /// that *did* honor it would fail to connect), then confirm a request
    /// to a real local server still succeeds -- which is only possible if
    /// the bogus proxy was never dialed.
    #[tokio::test]
    async fn no_proxy_ignores_http_proxy_env_var() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let app = axum::Router::new().fallback(|| async { "ok" });
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let client = {
            let _guard = ENV_LOCK.lock().unwrap();
            // Port 1 on loopback: nothing listens there, so honoring this
            // proxy would fail the request outright.
            std::env::set_var("HTTP_PROXY", "http://127.0.0.1:1");
            let client = build_http_client(&[], None).unwrap();
            std::env::remove_var("HTTP_PROXY");
            client
            // `_guard` drops here, before the `.await` below.
        };
        let resp = client.get(format!("http://{addr}/")).send().await;

        let resp =
            resp.expect("request must succeed -- it must never have gone via the bogus HTTP_PROXY");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    /// Spec E14, redirect half, at the level the shipped binary actually
    /// builds its client. `tests/proxy.rs`'s
    /// `a_redirect_from_upstream_is_returned_to_the_caller_unfollowed`
    /// proves the broker as a whole never follows a redirect, but that
    /// test exercises `spawn_broker`'s own client -- which, before this
    /// fix round, was a separately hand-built `reqwest::Client` that
    /// merely declared the same setting, not the client `main()` actually
    /// constructs. Deleting `.redirect(Policy::none())` from
    /// `build_http_client()` (or, now, from the
    /// `hardened_client_builder_pinned()`) would have left every
    /// test in the workspace green. This test exercises `build_http_client`
    /// directly, so a regression there is caught here regardless of
    /// whether `spawn_broker`'s client construction ever drifts.
    #[tokio::test]
    async fn build_http_client_does_not_follow_a_redirect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let app = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::FOUND,
                [(axum::http::header::LOCATION, "http://127.0.0.1:1/internal")],
            )
        });
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let client = build_http_client(&[], None).unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();

        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            resp.headers().get(axum::http::header::LOCATION).unwrap(),
            "http://127.0.0.1:1/internal"
        );
    }

    /// D3 smoke check: builds an `AppState` the exact same way `main()`'s
    /// own literal does -- including the `ws_tls_config:
    /// kubeclaw_broker::websocket::production_client_config()` field added
    /// by this task -- and proves it doesn't panic. This test binary
    /// (`cargo test --bin kubeclaw-broker`) is its own process, and
    /// nothing else in it ever calls
    /// `rustls::crypto::ring::default_provider().install_default()` the
    /// way `tests/websocket_tls_provider.rs`'s own regression test does
    /// deliberately avoid doing for *that* binary -- so this test genuinely
    /// exercises "no process-default `CryptoProvider` installed yet" for
    /// `main()`'s real call site, not just for `production_client_config`
    /// in isolation.
    #[test]
    fn app_state_construction_with_production_ws_tls_config_does_not_panic() {
        let catalog = Catalog { entries: vec![] }
            .into_servable(&[], None)
            .unwrap();
        let keyring = KeyRing::generate("k1");
        let _state = AppState {
            catalog,
            keyring,
            secrets: Arc::new(FileSecretStore {
                base_dir: std::env::temp_dir(),
            }),
            http: build_http_client(&[], None).unwrap(),
            static_pins: kubeclaw_broker::decision::PinnedResolver::new(),
            internal_ranges: vec![],
            api_server: None,
            resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
            tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
            tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
            ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
            public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
            ws_tls_config: kubeclaw_broker::websocket::production_client_config(),
            dynamic: None,
            public: None,
            job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
        };
    }

    #[tokio::test]
    async fn the_file_backend_store_serves_file_locators_and_refuses_external_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        std::fs::write(dir.path().join("creds").join("token"), "s3\n").unwrap();
        let store = build_secret_store(
            SecretBackendKind::File,
            dir.path().to_str().unwrap(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        let got = store
            .get(&SecretLocator::File {
                name: "creds".into(),
                key: "token".into(),
            })
            .await
            .unwrap();
        assert_eq!(got.value.as_str(), "s3");
        let err = store
            .get(&SecretLocator::External(ExternalRef::K8s {
                name: "n".into(),
                key: "k".into(),
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::Denied), "{err}");
    }

    fn public_only_catalog() -> Catalog {
        serde_json::from_value(serde_json::json!({"entries": [{"id": "web-public", "public": {"hosts": ["example.org"]}}]}))
            .unwrap()
    }

    #[test]
    fn api_server_must_resolve_covers_a_public_only_catalog() {
        // A public entry must never reach the API server, so its address must resolve into the deny-list (spec 4.6).
        let public = public_only_catalog();
        assert!(public.needs_internal_ranges() && !public.has_range_entries());
        assert!(api_server_must_resolve(&public, "file", false), "a public-only catalog forces resolution");
        let err = resolve_api_server(Some("kubernetes.default.svc".to_string()), api_server_must_resolve(&public, "file", false))
            .expect_err("a hostname KUBERNETES_SERVICE_HOST must fail closed for a public entry");
        assert!(err.to_string().contains("kubernetes.default.svc"));
        // Control: a host-only catalog on the file backend does not force it; dynamic services still do.
        let empty = Catalog { entries: vec![] };
        assert!(!api_server_must_resolve(&empty, "file", false));
        assert!(api_server_must_resolve(&empty, "vault", false));
        assert!(api_server_must_resolve(&empty, "file", true));
    }
}

use kubeclaw_coordinator::task::background::BackgroundJobs;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use kubeclaw_broker::shutdown::{drain_deadline, Shutdown};
use kubeclaw_broker::{Catalog, CredentialId, KeyRing};
use kubeclaw_coordinator::channel::{run_inbound_pruner, run_link_code_pruner, ChannelServiceImpl};
use kubeclaw_coordinator::config::JobRunnerKind;
use kubeclaw_coordinator::{
    admin_router, AdminState, AnthropicProvider, BlobState, CancelScheduleBuiltin,
    CancelTaskBuiltin, CapabilityClient, ConnectionRegistry, CoordinatorConfig, HttpMcpClient,
    JobRunner, JoinTasksBuiltin, K8sJobRunner, ListAttachmentsBuiltin, ListSchedulesBuiltin, ListTasksBuiltin,
    LlmProvider, ReadAttachmentBuiltin,
    LocalAuthenticator, MatrixVerifier, ReadMessageBuiltin, RegistryOutboundSink,
    ScheduleTurnBuiltin, TurnDeps,
};
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use sqlx::postgres::PgPoolOptions;
use tonic::transport::Server;
use uuid::Uuid;

const DEFAULT_MODEL: &str = "claude-3-5-sonnet-fake";

/// TTL on the identity token minted per capability call. Short-lived by
/// design (spec §5.1): it only needs to outlive one `tools/call` round
/// trip, not a whole turn.
const CAPABILITY_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// F1 follow-up (att-f1-brief.md): header-read timeout shared by the
/// admin and blob HTTP listeners (see `serve_admin`/`serve_blob` below,
/// which both go through `kubeclaw_coordinator::net::serve_with_header_timeout`
/// to reach it) -- guards against a client that trickles the request
/// line/headers themselves (slowloris). NOT applied to the gRPC listener,
/// see `GRPC_HTTP2_KEEPALIVE_INTERVAL`'s doc comment below.
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long open gRPC `Session` streams get to wind down after SIGTERM before
/// they are severed (see `run_server`).
const GRPC_SESSION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// F1 follow-up: gRPC (:9000) HTTP2 keepalive ping interval. The gRPC
/// `ChannelService` holds LONG-LIVED bidirectional streams (channel
/// `Register` sessions) -- a whole-request timeout (tonic's own
/// `Server::timeout()`) would apply to those streams too and silently end
/// every live channel session at this duration, so this deliberately does
/// NOT set one. HTTP2 keepalive pings instead reap a dead/stalled peer
/// (dropped connection, hung client) without touching a healthy
/// long-lived stream.
const GRPC_HTTP2_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a gRPC peer has to ack a keepalive ping before the connection
/// is considered dead and closed. Paired with
/// `GRPC_HTTP2_KEEPALIVE_INTERVAL` above.
const GRPC_HTTP2_KEEPALIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// TCP-level keepalive on the gRPC listener, alongside the HTTP2-level
/// keepalive above -- catches a peer whose TCP connection has gone dark
/// below the HTTP2 layer entirely (e.g. a dropped network path with no
/// RST/FIN ever delivered).
const GRPC_TCP_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(60);

/// The explicit opt-in gate for `seed-e2e-fixture` (Task 10 fix). A plain
/// function, not inlined into `main`, so the exact-match condition (not
/// merely "some truthy string") has a unit test.
fn seed_fixture_allowed() -> bool {
    std::env::var("KUBECLAW_ALLOW_SEED_FIXTURE").as_deref() == Ok("1")
}

/// ANSI colour escapes only when stdout is a terminal. In a container stdout is a pipe, and
/// escapes mid-line (`principal_id\e[0m\e[2m=\e[0m<uuid>`) break `kubectl logs | grep key=value`.
fn log_ansi(stdout_is_tty: bool) -> bool {
    stdout_is_tty
}

/// Equivalent to `tracing_subscriber::fmt::init()` for this crate's feature set (no `env-filter`:
/// `RUST_LOG` is parsed as `Targets`, an unset or invalid value falls back to the default max level),
/// except that ANSI follows [`log_ansi`] instead of being always on.
fn init_tracing() {
    use std::io::IsTerminal;
    use tracing_subscriber::{
        filter::{LevelFilter, Targets},
        layer::SubscriberExt,
        util::SubscriberInitExt,
    };
    let targets = match std::env::var("RUST_LOG") {
        Ok(var) => var
            .parse::<Targets>()
            .map_err(|e| eprintln!("Ignoring `RUST_LOG={var:?}`: {e}"))
            .unwrap_or_default(),
        Err(std::env::VarError::NotPresent) => {
            Targets::new().with_default(tracing_subscriber::fmt::Subscriber::DEFAULT_MAX_LEVEL)
        }
        Err(e) => {
            eprintln!("Ignoring `RUST_LOG`: {e}");
            Targets::new().with_default(tracing_subscriber::fmt::Subscriber::DEFAULT_MAX_LEVEL)
        }
    };
    tracing_subscriber::fmt()
        .with_ansi(log_ansi(std::io::stdout().is_terminal()))
        .with_max_level(LevelFilter::TRACE)
        .finish()
        .with(targets)
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    // Pin the process-default rustls CryptoProvider to ring. A production
    // `-p` build links ring only (guarded by
    // tests/rustls_crypto_provider_unification.rs), but a `--workspace` build
    // unifies BOTH ring and aws-lc-rs onto rustls, making the implicit
    // default lookup (inside sqlx/kube-client TLS setup) panic. Binary code on
    // purpose: library code must never install a default (see
    // kubeclaw-broker's websocket.rs). Err means something already installed
    // one, which is fine.
    if rustls::crypto::ring::default_provider()
        .install_default()
        .is_err()
    {
        tracing::warn!("a process-default rustls CryptoProvider was already installed");
    }

    // `kubeclaw-coordinator seed-e2e-fixture ...` is test-only surface
    // (Task 10) -- dispatched manually, the same way
    // `kubeclaw-broker init-keyring` is, rather than making the whole
    // binary a clap `Subcommand` tree the normal server-mode entrypoint
    // (invoked with no args at all, per e2e/manifests/coordinator.yaml)
    // would then have to route through too.
    let mut argv = std::env::args();
    let _prog = argv.next();
    if let Some(cmd) = argv.next() {
        if cmd == "seed-e2e-fixture" {
            // Task 10 fix: this subcommand inserts role/role_permission/
            // role_binding rows granting `invoke` on any resource to any
            // principal, bypassing the coordinator's own authz path
            // entirely, and its `DELETE FROM "user"` is scoped only by a
            // CLI flag with no confirmation. The release Dockerfile builds
            // this exact binary with no feature exclusion, so the only
            // thing standing between a real production database and this
            // surface is this explicit opt-in env var -- checked before
            // any argument parsing that could have side effects.
            if !seed_fixture_allowed() {
                anyhow::bail!(
                    "seed-e2e-fixture is test-only surface and must never be pointed at a real \
                     database; set KUBECLAW_ALLOW_SEED_FIXTURE=1 to run it (the e2e harness sets \
                     this itself)"
                );
            }
            let args = SeedFixtureArgs::parse_from(
                std::iter::once("kubeclaw-coordinator seed-e2e-fixture".to_string()).chain(argv),
            );
            return run_seed_e2e_fixture(args).await;
        }
        if cmd == "mint-workload-token" {
            // M2c Task 8 ruling: architecture §5 says the coordinator mints a
            // capability token "when it creates a tool Job, or a channel or
            // capability Deployment" -- but the coordinator does not create
            // channel/capability Deployments, operator-authored manifests do
            // (verified: `KeyRing::mint` is called only from `jobs/k8s.rs`,
            // for a tool Job it DOES create, and `llm/anthropic.rs`, for its
            // own outbound calls). Growing a Deployment controller to close
            // that gap is a much larger change nothing else needs yet, so
            // this subcommand is the smallest thing that works: an operator
            // mints a token exactly once, offline, and seeds it into a
            // Secret the workload mounts -- the same bootstrap shape
            // `broker-signing-key` already uses (a value generated outside
            // the cluster, then `kubectl create secret --from-file`).
            //
            // Deliberately NOT gated behind `KUBECLAW_ALLOW_SEED_FIXTURE`,
            // unlike `seed-e2e-fixture` above. That gate exists because
            // `seed-e2e-fixture` bypasses the coordinator's own authz path
            // by writing role/role_binding rows directly into the database
            // -- a capability unlocked by mere database access. This
            // subcommand does neither: it touches no database at all, and
            // everything it can do (mint a token naming any workload,
            // principal or credential id) is already fully available to
            // anyone who can read the keyring file, via `KeyRing::mint`
            // itself (a public library function) or by hand-signing a JWT
            // with the same Ed25519 key. The keyring file -- the same
            // trust boundary `kubeclaw-broker init-keyring` already treats
            // as unguarded -- is the real boundary here, not this command.
            let args = MintWorkloadTokenArgs::parse_from(
                std::iter::once("kubeclaw-coordinator mint-workload-token".to_string()).chain(argv),
            );
            return run_mint_workload_token(args);
        }
        if cmd == "unpack-workspace" {
            // A5: no database, no Kubernetes client, no network at all --
            // this subcommand only ever reads stdin and writes to the
            // directory it's given, matching the init container's own
            // withheld-everything-else posture (no token, no env, no SA).
            let dir = argv
                .next()
                .context("unpack-workspace requires a directory argument")?;
            if argv.next().is_some() {
                anyhow::bail!(
                    "unpack-workspace takes exactly one argument (the directory), got extra \
                     arguments"
                );
            }
            let mut stdin = std::io::stdin();
            return unpack_workspace(std::path::Path::new(&dir), &mut stdin);
        }
        anyhow::bail!("unknown subcommand: {cmd}");
    }

    run_server().await
}

// ---------- mint-workload-token ----------

/// Operator entry point for minting a broker capability token for a
/// workload the coordinator itself never provisions (a channel or
/// capability Deployment -- see the ruling above `main`'s dispatch on this
/// subcommand).
///
/// B11: this subcommand cannot read `channel_manifest.allowed_entries` --
/// it opens no database connection by design, running fully offline
/// against only the keyring file. For a CHANNEL adapter's token, use
/// `kubeclaw-admin channel-token mint` instead: it is the only path that
/// enforces a channel type's allowed_entries, at both registration and
/// mint time. This subcommand remains the only way to mint a token for a
/// capability Deployment, which has no equivalent allow-list.
#[derive(Parser, Debug)]
struct MintWorkloadTokenArgs {
    /// Path to the KeyRing JSON file (the same file `KUBECLAW_KEYRING_PATH`
    /// names, or a copy of it) -- loaded, never generated, so the minted
    /// token verifies against whatever broker shares this key.
    #[arg(long)]
    keyring_path: std::path::PathBuf,
    /// The `workload` claim: identifies which workload this token was
    /// minted for, for audit purposes -- never checked by the broker's own
    /// authorization decision (that's `creds`).
    #[arg(long)]
    workload: String,
    /// The `sub` claim.
    #[arg(long)]
    principal: String,
    /// A catalog entry id this token authorizes spending, repeatable. Must
    /// match a `CatalogEntry.id` exactly (`proxy.rs`'s fail-closed check).
    #[arg(long = "credential", required = true)]
    credential: Vec<String>,
    #[arg(long, default_value_t = 3600)]
    ttl_secs: u64,
}

fn run_mint_workload_token(args: MintWorkloadTokenArgs) -> anyhow::Result<()> {
    let keyring = KeyRing::load(&args.keyring_path).with_context(|| {
        format!(
            "loading keyring at {} to mint a workload token",
            args.keyring_path.display()
        )
    })?;
    let creds: Vec<CredentialId> = args.credential.into_iter().map(CredentialId).collect();
    let token = keyring
        .mint(
            &args.workload,
            &args.principal,
            &creds,
            std::time::Duration::from_secs(args.ttl_secs),
        )
        .context("minting workload token")?;
    println!("TOKEN={token}");
    Ok(())
}

// ---------- unpack-workspace ----------

/// The init container's own job (spec §4/A5): decode the frame stream
/// already on stdin, validate it (`workspace_frame::decode_frames`
/// does the length-bound/size/sha256 checks), write each file at
/// `<dir>/<index>-<sha256[..16]>.<ext>` with mode 0444, then
/// `<dir>/manifest.json` (also 0444) -- written LAST and atomically (via
/// a temp file + rename), so a reader can never observe a manifest naming
/// a file that isn't there yet. On ANY failure after `decode_frames`
/// returns `Ok` -- a write/fchmod failure on attachment N, a path
/// collision, a full `emptyDir` -- every path this call already created
/// (including the manifest's own temp file) is best-effort removed before
/// the error propagates, so a failed run normally leaves the directory
/// exactly as it started, not a partial write. "Best-effort": a removal
/// failure here is swallowed, not escalated -- the original error is
/// already what gets reported, and this process is about to exit
/// non-zero regardless. Pure over its two inputs (a directory and
/// anything implementing `Read`), so the temp-dir tests below never
/// touch real stdin.
///
/// Every attachment file is created with `create_new` (`O_CREAT|O_EXCL`),
/// never `create`/`truncate` -- this refuses to follow an existing
/// symlink or overwrite an existing file at the computed path, even
/// though the filename is always derived from `index`+`sha256`+`ext`
/// (never a header-supplied string) and the directory is a fresh
/// `emptyDir` this process has not written into before.
fn unpack_workspace(dir: &std::path::Path, input: &mut impl std::io::Read) -> anyhow::Result<()> {
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let decoded = kubeclaw_coordinator::workspace_frame::decode_frames(input)
        .context("decoding attachment frame stream")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    // Every path created from here on is recorded in `written` as soon as
    // `create_new` succeeds -- before `write_all`/`set_permissions` on
    // that same file, so a failure on either of those still cleans up the
    // half-written file it was about to fail on, not just the ones
    // before it. The whole body runs as one `FnMut` closure purely so
    // `written` can be populated incrementally and then swept on any
    // `Err` without a second, parallel function signature to keep in
    // sync.
    let mut written: Vec<std::path::PathBuf> = Vec::new();
    let result = (|| -> anyhow::Result<()> {
        let mut manifest = Vec::new();
        for (index, att) in decoded.iter().enumerate() {
            let ext = kubeclaw_coordinator::workspace_frame::extension_for_mime(&att.mime);
            let short_sha = &att.sha256[..att.sha256.len().min(16)];
            let filename = format!("{index}-{short_sha}.{ext}");
            let path = dir.join(&filename);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            written.push(path.clone());
            file.write_all(&att.bytes)
                .with_context(|| format!("writing {}", path.display()))?;
            // fchmod on the open handle, not a path-based chmod -- no
            // TOCTOU window, and tightens the file to read-only now that
            // the tool container never needs to modify an attachment it
            // was handed.
            file.set_permissions(fs::Permissions::from_mode(0o444))
                .with_context(|| format!("setting 0444 on {}", path.display()))?;
            drop(file);
            manifest.push(serde_json::json!({
                "path": path.to_string_lossy(),
                "mime": att.mime,
                "size": att.bytes.len(),
                "sha256": att.sha256,
            }));
        }

        // Written last, and atomically: build the full manifest in a temp
        // file first, chmod it (fchmod, same TOCTOU-free handle-based
        // tightening as above), then rename it into place. `rename(2)`
        // within the same directory/filesystem is atomic, so no reader of
        // `manifest.json` can ever observe a partially-written file, and
        // a process killed mid-write leaves only the (unreferenced) temp
        // file behind, never a manifest.json claiming success.
        let manifest_path = dir.join("manifest.json");
        let tmp_path = dir.join(".manifest.json.tmp");
        let mut tmp_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp_path)
            .with_context(|| format!("creating {}", tmp_path.display()))?;
        written.push(tmp_path.clone());
        tmp_file
            .write_all(&serde_json::to_vec(&manifest)?)
            .with_context(|| format!("writing {}", tmp_path.display()))?;
        tmp_file
            .set_permissions(fs::Permissions::from_mode(0o444))
            .with_context(|| format!("setting 0444 on {}", tmp_path.display()))?;
        drop(tmp_file);
        fs::rename(&tmp_path, &manifest_path).with_context(|| {
            format!(
                "renaming {} to {}",
                tmp_path.display(),
                manifest_path.display()
            )
        })?;
        // The rename succeeded: `tmp_path` no longer exists under that
        // name (it's now the live `manifest.json`, which must NEVER be
        // swept by the cleanup below). Drop it from the list, even though
        // nothing after this point in the closure can fail.
        written.pop();
        Ok(())
    })();

    if result.is_err() {
        for path in &written {
            let _ = fs::remove_file(path);
        }
    }
    result
}

async fn run_server() -> anyhow::Result<()> {
    // Installed before any startup work (keyring load, DB connect,
    // migrations, binds). A signal that arrives while still starting up
    // exits 0 promptly; once serving, `serving` is set and the graceful
    // drain in `run_server_inner` takes over instead.
    let shutdown = kubeclaw_broker::shutdown::install_signal_handler()?;
    // The loop registry reads it to tell an expected loop end (shutdown) from a dead loop.
    kubeclaw_coordinator::supervise::watch_shutdown(shutdown.clone());
    // Whatever way this function returns (graceful end or a startup error after loops were spawned), the loops that the runtime
    // then drops are ending with the process, not crashing: without this each logs an error that buries the real one.
    let _ending = kubeclaw_coordinator::supervise::MarkShuttingDownOnDrop;
    let serving = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let during_startup = {
        let shutdown = shutdown.clone();
        let serving = serving.clone();
        async move {
            shutdown.wait().await;
            if serving.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        r = run_server_inner(shutdown.clone(), serving) => r,
        _ = during_startup => {
            tracing::info!("shutdown signal received during startup; exiting");
            Ok(())
        }
    }
}

async fn run_server_inner(
    shutdown: Shutdown,
    serving: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    // Validated FIRST, before any DB or network work (spec §8, D3): a
    // deployment configured with an unusable window should fail fast at
    // startup, not partway through its first turn once `TurnDeps` is
    // already built and traffic is already flowing.
    let context_window_tokens = kubeclaw_coordinator::turn::context::parse_context_window(
        std::env::var("KUBECLAW_CONTEXT_WINDOW_TOKENS")
            .ok()
            .as_deref(),
    )?;
    // The output limit is bounded by the window (a quarter of it), so it is parsed right after it and before any DB or network work.
    let max_output_tokens = kubeclaw_coordinator::turn::context::parse_max_output_tokens(
        std::env::var("KUBECLAW_MAX_OUTPUT_TOKENS").ok().as_deref(),
        context_window_tokens,
    )?;
    // Opt-in model thinking: validated against the output limit, before any DB or network work.
    let thinking_budget = kubeclaw_coordinator::turn::context::parse_thinking_budget(
        std::env::var("KUBECLAW_THINKING_BUDGET_TOKENS").ok().as_deref(),
        max_output_tokens,
    )?;
    let large_attachment_max_bytes = kubeclaw_coordinator::blob::parse_large_attachment_max_bytes(
        std::env::var("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES")
            .ok()
            .as_deref(),
    )?;
    // An oversized default prompt stops startup, never truncated (spec §3.2).
    let default_system_prompt =
        kubeclaw_coordinator::turn::system_prompt::default_system_prompt_from_env(|k| {
            std::env::var(k).ok()
        })?;

    // `load` also installs the OIDC clock-skew leeway, before any OidcVerifier is built.
    let config = CoordinatorConfig::load()?;
    // A model window with no room for the output limit would let a subagent run never make progress (D5): refuse at startup.
    kubeclaw_coordinator::config::validate_model_windows(&config.model_windows, max_output_tokens)?;
    // Optional TLS on 9000/9001/9002 (docs/INSTALL.md "Listener TLS"). Loaded eagerly so a bad
    // file is a startup error, never a silent plaintext fallback.
    let listener_tls = match &config.listener_tls {
        Some(f) => {
            let t = kubeclaw_coordinator::net::ListenerTls::load(&f.cert_file, &f.key_file)?;
            tracing::info!("TLS enabled on the gRPC, blob and admin listeners");
            Some(t)
        }
        None => {
            tracing::info!(
                "listener TLS not configured: gRPC, blob and admin listeners are plaintext"
            );
            None
        }
    };

    // G6a: operator CA roots for capability endpoints. Read ONCE, here, before the database and before any listener:
    // a bad bundle stops the process (never a silent fallback to system roots), and the ONE client built from it below
    // is shared by the turn loop and the gateway's `/mcp` callee dials (SD12).
    let capability_roots = match std::env::var_os(kubeclaw_coordinator::capability::CA_BUNDLE_ENV) {
        Some(path) => {
            kubeclaw_coordinator::capability::load_extra_roots(std::path::Path::new(&path))?
        }
        None => Vec::new(),
    };

    let pool = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    kubeclaw_store::run_migrations(&pool)
        .await
        .context("running database migrations")?;
    kubeclaw_coordinator::db_metrics::set_pool(&pool);
    kubeclaw_coordinator::outbox_metrics::spawn_sampler(pool.clone(), kubeclaw_coordinator::outbox_metrics::SAMPLE_INTERVAL);
    kubeclaw_coordinator::retention::spawn(
        pool.clone(),
        kubeclaw_coordinator::retention::RetentionSettings::from_config(&config),
        config.retention_tick_secs,
    );
    // Spec V3: the dedicated readiness checker (own one-connection pool, outside the main pool's limit) starts before any listener
    // serves; `/readyz` on the blob listener reads its state.
    let readiness = kubeclaw_coordinator::readiness::Readiness::new(kubeclaw_coordinator::readiness::CHECK_INTERVAL);
    kubeclaw_coordinator::readiness::spawn_checker(readiness.clone(), &config.database_url)
        .context("starting the readiness checker")?;
    // No live approval registry survives a restart, so every `pending` approval row is stale. Before any listener serves.
    // Correct only because the coordinator is a single replica with strategy `Recreate` (deploy/base/coordinator.yaml), so no
    // peer can own a live pending approval (docs/specs/2026-11-20-v2-structured-approvals.md section 3).
    kubeclaw_coordinator::turn::approval_row::sweep_on_start(&pool).await;

    let catalog_raw = std::fs::read_to_string(&config.catalog_path)
        .with_context(|| format!("reading catalog at {}", config.catalog_path.display()))?;
    let catalog_json: serde_json::Value =
        serde_json::from_str(&catalog_raw).context("catalog file was not valid JSON")?;
    let catalog = Catalog::from_json(&catalog_json).context("validating catalog")?;
    if config.job_runner != kubeclaw_coordinator::config::JobRunnerKind::None {
        if let Some(w) = kubeclaw_coordinator::config::proxy_unset_warning(&catalog, &config.broker_proxy_url) {
            tracing::warn!("{w}");
        }
    }
    // docs/specs/2026-10-26-v2-egress-profiles.md P3/P8/P11: the file was loaded (and validated) by `from_env`.
    let egress_profiles = config.egress_profiles.clone();
    for w in egress_profiles.digest_warnings() {
        tracing::warn!("{w}");
    }
    for line in egress_profiles.summary_lines() {
        tracing::info!("{line}");
    }
    // A service named like a static catalog id would make a manifest's `credentials: [x]` ambiguous (spec section 3), and a catalog
    // entry called `s` would be shadowed by the broker's `/s/<uuid>` route. Fail closed at startup, naming the offenders; the
    // operator renames the catalog entry or runs `kubeclaw-admin service rm`.
    let reserved = kubeclaw_coordinator::secrets::names::reserved_catalog_ids(&catalog);
    if !reserved.is_empty() {
        anyhow::bail!(
            "the static catalog uses the reserved credential id {reserved:?} (the broker's dynamic-service route prefix); rename the entry"
        );
    }
    let collisions = kubeclaw_coordinator::secrets::names::catalog_collisions(&pool, &catalog)
        .await
        .context("checking service names against the static catalog")?;
    if !collisions.is_empty() {
        anyhow::bail!(
            "service names collide with static catalog credential ids: {collisions:?}; rename the catalog entry or remove the service"
        );
    }
    config
        .gateway
        .check_catalog(&catalog)
        .context("checking the gateway operation upstreams against the broker catalog")?;

    let drifted = kubeclaw_coordinator::admin::catalog_drift::find_catalog_drift(&pool, &catalog)
        .await
        .context("checking registered manifests for catalog drift")?;
    kubeclaw_coordinator::admin::catalog_drift::log_catalog_drift(&drifted);

    // Load, never generate -- this process shares the broker's own signing
    // key material (architecture spec §5.1); minting a fresh one here would
    // produce tokens the broker can never verify.
    let keyring = KeyRing::load(&config.keyring_path).with_context(|| {
        format!(
            "loading keyring at {} -- it must be the same file the broker loads",
            config.keyring_path.display()
        )
    })?;

    // `none` builds no Kubernetes client at all: tool calls are refused and the workload-identity exchange fails closed.
    let (jobs, token_reviewer): (
        Arc<dyn JobRunner>,
        Arc<dyn kubeclaw_coordinator::gateway::token_review::TokenReviewer>,
    ) = match config.job_runner {
        JobRunnerKind::Kubernetes => {
            let kube_client = kube::Client::try_default()
                .await
                .context("building a Kubernetes client (reads in-cluster config or KUBECONFIG)")?;
            // The gateway's TokenReview client (the workload-identity exchange) shares the connection.
            let review_client = kube_client.clone();
            let k8s_runner = K8sJobRunner::new(
                kube_client,
                config.namespace.clone(),
                keyring.clone(),
                catalog.clone(),
                config.restricted_dns_ip.clone(),
                config.workspace_init_image.clone(),
            )
            .with_scratch_max_mib(config.background.scratch_max_mib)
            .with_shm_max_mib(config.background.shm_max_mib)
            .with_tool_output_max_bytes(config.tool_output_max_bytes)
            .with_broker_proxy(config.broker_proxy_url.as_ref().map(|p| p.to_string()))
            .with_egress_profiles(egress_profiles.clone());
            // W4: logs once whether the coordinator may exec into pods (the optional warm-sandboxes RBAC component).
            k8s_runner.probe_warm_exec().await;
            // V13: likewise whether it may create PVCs (the optional managed-volumes RBAC component); cached for `volume_available`.
            // Skipped with the switch off (nothing offers volumes then); `volume_available` probes lazily, which is all the sweep's cleanup needs.
            if config.volumes {
                k8s_runner.probe_volumes().await;
            } else {
                tracing::info!("KUBECLAW_VOLUMES is off: the managed volume RBAC probe is skipped at startup");
            }
            (
                Arc::new(k8s_runner),
                Arc::new(
                    kubeclaw_coordinator::gateway::token_review::K8sTokenReviewer::new(
                        review_client,
                    ),
                ),
            )
        }
        JobRunnerKind::None => {
            tracing::warn!("KUBECLAW_JOB_RUNNER=none: tool execution and workload-identity exchange are disabled");
            (
                Arc::new(kubeclaw_coordinator::jobs::DisabledJobRunner),
                Arc::new(kubeclaw_coordinator::gateway::token_review::DisabledTokenReviewer),
            )
        }
    };

    // `AnthropicProvider` hardcodes the `/anthropic/v1/messages` suffix
    // that matches its own `ANTHROPIC_CREDENTIAL` constant ("anthropic"),
    // so it wants the *bare* broker origin -- but
    // `KUBECLAW_BROKER_ANTHROPIC_BASE_URL` (the same shape every catalog
    // consumer, e.g. a tool Job's `base_url_envs`, gets: `<broker>/
    // <catalog-entry-id>`) already carries that `/anthropic` suffix. This
    // strip is the one place that seam is bridged; see
    // `CoordinatorConfig::broker_anthropic_base_url`'s doc comment.
    let broker_bare_base_url = config
        .broker_anthropic_base_url
        .strip_suffix("/anthropic")
        .unwrap_or(&config.broker_anthropic_base_url)
        .to_string();
    let llm: Arc<dyn LlmProvider> = Arc::new(
        AnthropicProvider::new(broker_bare_base_url.clone()).with_keyring(keyring.clone()),
    );

    let registry = Arc::new(ConnectionRegistry::new());

    // Fix A (final review round): wires `ConnectionRegistry`'s redelivery
    // observer to the store so a buffered schedule result that actually
    // reaches its channel on reconnect clears `pending_delivery` -- the
    // transition `fire_one`'s own `RouteOutcome::Delivered` check can only
    // ever catch for a connection that was already live *when the schedule
    // fired*. The hook itself must not block `attach` (a synchronous,
    // lock-holding call), so it only ever spawns the async DB write and
    // returns immediately.
    {
        let hook_pool = pool.clone();
        registry.set_on_redelivered(Arc::new(move |turn_id: &str| {
            let pool = hook_pool.clone();
            let turn_id = turn_id.to_string();
            tokio::spawn(async move {
                if let Err(e) = kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(
                    &pool, &turn_id,
                )
                .await
                {
                    tracing::error!(
                        error = %e,
                        turn_id = %turn_id,
                        "failed to clear pending_delivery after a redelivered schedule result"
                    );
                }
            });
        }));
    }

    // #155: the cached per-instance `acks` flags, so the end path never queries the database to decide whether to
    // store an end. Loaded before anything can send one.
    registry.load_acks_flags(kubeclaw_store::registry::load_acks_flags(&pool).await?);
    kubeclaw_coordinator::channel::outbox::wire(&registry, pool.clone());
    // #155: the resend worker (a sweep at once, then every tick) resends unacknowledged stored channel ends, expires old ones
    // and prunes finished rows.
    let _channel_outbox_worker = kubeclaw_coordinator::channel::outbox::spawn_worker(
        pool.clone(),
        registry.clone(),
        kubeclaw_coordinator::channel::outbox::WORKER_TICK,
    );

    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());

    let policy: Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync> =
        Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone()));

    // Kept by name: its activity hub is set once the turn control exists (below).
    let cancel_task_tool = Arc::new(CancelTaskBuiltin::new(pool.clone()));
    let mut builtins: Vec<Arc<dyn kubeclaw_coordinator::turn::tools::BuiltinTool>> = vec![
        Arc::new(ScheduleTurnBuiltin::new(pool.clone())),
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        Arc::new(CancelScheduleBuiltin::new(pool.clone())),
        Arc::new(ListTasksBuiltin::new(pool.clone())),
        cancel_task_tool.clone(),
        Arc::new(JoinTasksBuiltin::new(pool.clone())),
        Arc::new(ReadMessageBuiltin::new(
            pool.clone(),
            policy.clone(),
            context_window_tokens,
        )),
        Arc::new(ReadAttachmentBuiltin::new(pool.clone())),
        Arc::new(ListAttachmentsBuiltin::new(pool.clone())),
        Arc::new(kubeclaw_coordinator::identity_link::LinkDeviceBuiltin::new(
            pool.clone(),
            policy.clone(),
        )),
    ];

    let capabilities: Arc<dyn CapabilityClient> = Arc::new(
        HttpMcpClient::with_extra_roots(
            kubeclaw_coordinator::capability::CAPABILITY_CALL_TIMEOUT,
            capability_roots,
        )
        // The broker base the gateway's `UpstreamClient` uses; an upstream capability is reached through it.
        .with_broker(broker_bare_base_url.clone(), keyring.clone()),
    );

    // `oidc_issuer`/`oidc_audience`/`broker_oidc_jwks_url` are optional as a
    // group (`CoordinatorConfig::from_env`'s doc comment) -- a deployment
    // with no OIDC IdP configured wires no verifier at all, and any channel
    // manifest demanding verified identity is refused rather than assumed
    // satisfied.
    let oidc = match (
        &config.oidc_issuer,
        &config.oidc_audience,
        &config.broker_oidc_jwks_url,
    ) {
        (Some(issuer), Some(audience), Some(jwks_url)) => {
            Some(Arc::new(kubeclaw_coordinator::OidcVerifier::new(
                issuer.clone(),
                audience.clone(),
                jwks_url.clone(),
            )))
        }
        _ => None,
    };

    // `KUBECLAW_BROKER_MATRIX_VERIFY_URL` is optional on its own (M2d Task
    // 4): a deployment with no Matrix channel configured never wires a
    // `MatrixVerifier`, and a channel manifest declaring `matrix_event`
    // verification is refused in that case (`channel/mod.rs`'s
    // `deps.matrix` check), never assumed satisfied.
    let matrix = config
        .broker_matrix_verify_url
        .as_ref()
        .map(|url| Arc::new(MatrixVerifier::new(url.clone(), Some(keyring.clone()))));

    // `KUBECLAW_BROKER_VERIFY_BASE_URL` is optional on its own (risk 97
    // gap-closure): a deployment with no `signed_webhook` channel
    // configured never wires a `SignedWebhookVerifier`, and a channel
    // manifest declaring that scheme is refused in that case
    // (`channel/mod.rs`'s `deps.signed_webhook` check), never assumed
    // satisfied -- same fail-closed rule `matrix` above follows.
    let signed_webhook = config.broker_verify_base_url.as_ref().map(|url| {
        Arc::new(kubeclaw_coordinator::SignedWebhookVerifier::new(
            url.clone(),
            Some(keyring.clone()),
        ))
    });

    let channel_verifiers = kubeclaw_coordinator::admin::ChannelVerifiers::from_settings(
        config.oidc_issuer.as_deref(),
        config.oidc_audience.as_deref(),
        config.broker_oidc_jwks_url.as_deref(),
        config.broker_matrix_verify_url.as_deref(),
        config.broker_verify_base_url.as_deref(),
    );
    assert_eq!(channel_verifiers.oidc, oidc.is_some());
    assert_eq!(channel_verifiers.matrix, matrix.is_some());
    assert_eq!(channel_verifiers.signed_webhook, signed_webhook.is_some());
    tracing::info!("{}", channel_verifiers.oidc_startup_line());
    for line in channel_verifiers.other_startup_lines() {
        tracing::info!("{line}");
    }

    // Both credential types reach the admin surface, per spec §1: local
    // accounts AND OIDC. The M2c whole-branch review found this wired to
    // `LocalAuthenticator` alone, which made §1's "gives OIDC a consumer
    // independent of any channel" false -- OIDC worked only through a
    // channel. The seam existed and was built for two implementations; the
    // line joining them was simply never written.
    //
    // `oidc` is `None` on an install with no IdP configured, and a
    // `Credentials::Oidc` then fails closed rather than falling back.
    //
    // The admin surface has its OWN verifier (#12): built from the admin
    // audience, never from `oidc`, so a channel ID token is not an admin login.
    let admin_oidc = config.admin_oidc.as_ref().map(|c| {
        Arc::new(kubeclaw_coordinator::OidcVerifier::new(
            c.issuer.clone(),
            c.audience.clone(),
            c.jwks_url.clone(),
        ))
    });
    if let Some(w) =
        kubeclaw_coordinator::config::AdminOidcConfig::orphan_warning(|k| std::env::var(k).ok())
    {
        tracing::warn!("{w}");
    }
    if admin_oidc.is_none() {
        tracing::info!(
            "admin OIDC login is disabled: KUBECLAW_ADMIN_OIDC_AUDIENCE is not set \
             (channel OIDC audiences are never accepted for admin login)"
        );
    }
    let oidc_authenticator: Option<Arc<dyn kubeclaw_coordinator::auth::Authenticator>> =
        admin_oidc.as_ref().map(|verifier| {
            Arc::new(kubeclaw_coordinator::auth::OidcAuthenticator::new(
                verifier.clone(),
                pool.clone(),
            )) as Arc<dyn kubeclaw_coordinator::auth::Authenticator>
        });
    // Shared with the workload gateway (Task 9): one live-turn set.
    let live_turns = Arc::new(kubeclaw_coordinator::turn::live::LiveTurns::default());
    // C17: shared the same way, between the turn loop (registers) and the gateway (serves).
    let pending_attachments =
        Arc::new(kubeclaw_coordinator::turn::live::PendingAttachments::default());
    // F1: one large-read semaphore for the blob listener and the workload gateway, so the bound is process-wide.
    let large_reads = Arc::new(tokio::sync::Semaphore::new(
        kubeclaw_coordinator::blob::MAX_LARGE_READS,
    ));
    // G5a: one registry per process for per-conversation ordering, cancellation and the turn
    // deadline; shared with the channel service (via `deps`) and the admin surface.
    // Tool output rules: the first snapshot is built BEFORE any listener opens (an unreadable table fails startup).
    let output_rules = kubeclaw_coordinator::output_rules::OutputRules::load(&pool, config.tool_output_scan_budget)
        .await
        .context("loading tool output rules")?;
    let turn_control = Arc::new(
        kubeclaw_coordinator::turn::control::TurnControl::from_config(&config).with_output_rules(output_rules.clone()),
    );
    kubeclaw_coordinator::turn::metrics::set_control(&turn_control);
    cancel_task_tool.set_activity(turn_control.activity().clone());
    // G6c: the capability health handle. Loaded BEFORE any listener serves (SD11): an `unreachable` capability stays hidden
    // from the first turn after a restart. ONE handle is shared by the turn loop, the workload gateway, the admin surface
    // and the prober.
    let health = kubeclaw_coordinator::capability::health::CapabilityHealth::load(pool.clone())
        .await
        .context("loading capability health")?;
    // Secret backends: the broker's internal write endpoint is the ONLY way this process stores a secret value; the coordinator
    // never reads one. A malformed `KUBECLAW_SECRET_BACKEND` / `KUBECLAW_BROKER_INTERNAL_URL` aborts startup.
    let secrets_cfg = Arc::new(
        kubeclaw_coordinator::secrets::SecretsConfig::from_lookup(|k| std::env::var_os(k))
            .context("reading the secret backend configuration")?,
    );
    let secret_writer: Arc<dyn kubeclaw_coordinator::secrets::writer::SecretWriter> = Arc::new(
        kubeclaw_coordinator::secrets::writer::BrokerSecretWriter::new(
            &secrets_cfg.broker_internal_url,
            keyring.clone(),
        )
        .context("building the broker secret writer")?,
    );
    // The boundary policy (spec section 4.4). An absent file is a normal state (user-owned services disabled; operator templates and
    // services need none); a PRESENT but malformed one aborts startup rather than silently disabling or widening anything.
    let service_policy: Option<Arc<kubeclaw_broker::service_policy::ServicePolicy>> =
        match &secrets_cfg.service_policy_path {
            Some(path) if path.exists() => {
                let policy = kubeclaw_broker::service_policy::ServicePolicy::load(path)
                    .with_context(|| {
                        format!("loading the service boundary policy at {}", path.display())
                    })?;
                tracing::info!(
                    path = %path.display(),
                    host_patterns = policy.host_patterns.len(),
                    ports = ?policy.ports,
                    max_services_per_user = policy.max_services_per_user,
                    "service boundary policy present: user services follow the grants"
                );
                Some(Arc::new(policy))
            }
            Some(path) => {
                tracing::info!(path = %path.display(), "service boundary policy file absent: user services are disabled");
                None
            }
            None => {
                tracing::info!("KUBECLAW_SERVICE_POLICY_PATH unset: user services are disabled");
                None
            }
        };
    let service_ctx = Arc::new(kubeclaw_coordinator::secrets::resolve::ServiceContext {
        catalog: Arc::new(catalog.clone()),
        policy: service_policy.clone(),
        broker_base_url: broker_bare_base_url.clone(),
    });
    // Spec 5.4: the user service tools. Offered only in DIRECT turns; without the boundary policy (`service_policy` None) `service_add`
    // refuses in every mode, grants or not (P10).
    let user_services_ctx = Arc::new(
        kubeclaw_coordinator::secrets::user_services::UserServicesCtx::new(
            pool.clone(),
            policy.clone(),
            service_policy.clone(),
            service_ctx.catalog.clone(),
            secret_writer.clone(),
            Arc::new(
                kubeclaw_coordinator::secrets::user_services::LifecycleDeleter::new(
                    kubeclaw_coordinator::secrets::lifecycle::LifecycleDeps {
                        pool: pool.clone(),
                        writer: secret_writer.clone(),
                    },
                ),
            ),
            secrets_cfg.backend,
        ),
    );
    builtins.push(Arc::new(
        kubeclaw_coordinator::secrets::user_services::ServicesListBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    builtins.push(Arc::new(
        kubeclaw_coordinator::secrets::user_services::ServiceAddBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    builtins.push(Arc::new(
        kubeclaw_coordinator::secrets::user_services::ServiceRemoveBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    // Spec 5.6: approve / reject notices to the service's origin conversation (deferred while the adapter is offline, dropped after 24 h).
    let _service_notice_worker = kubeclaw_coordinator::secrets::notice::spawn_service_notice_worker(
        pool.clone(),
        sink.clone(),
    );
    // docs/specs/2026-10-30-v2-hook-notices.md 4.6: capability notices queued by a hook's `_meta["kubeclaw/notice"]`, delivered to the
    // conversation the hook ran for (deferred while the adapter is offline, pruned after 24 h).
    let _hook_notice_worker = kubeclaw_coordinator::hook_notice::spawn_hook_notice_worker(
        pool.clone(),
        sink.clone(),
        std::time::Duration::from_secs(config.hook_notice_tick_secs),
    );
    // docs/specs/2026-11-25-v2-parked-approval-notices.md A1: the announcements of parked background approvals (and the one follow-up once
    // resolved elsewhere), delivered to the run's conversation while the adapter has a live session.
    // KUBECLAW_PARKED_APPROVAL_NOTICES=false: no worker at all, so already-queued notices are not delivered either (they wait, and are
    // dropped with their request or by the next enabled worker's prune).
    let _parked_notice_worker = config.parked_approval_notices.then(|| {
        kubeclaw_coordinator::parked_notice::spawn_parked_notice_worker(
            pool.clone(),
            sink.clone(),
            kubeclaw_coordinator::parked_notice::TICK,
        )
    });
    let coordinator_model = std::env::var("KUBECLAW_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
    let jobs_for_admin = jobs.clone();
    let deps = Arc::new(TurnDeps {
        services: service_ctx.clone(),
        background: Arc::new(BackgroundJobs::new(config.background.clone()).with_output_rules(output_rules.clone())),
        pool: pool.clone(),
        policy: policy.clone(),
        llm,
        jobs,
        outbound: sink.clone(),
        builtins,
        capabilities: capabilities.clone(),
        keyring: Some(keyring.clone()),
        capability_token_ttl: CAPABILITY_TOKEN_TTL,
        identity_token_max_bytes: config.gateway.identity_token_max_bytes,
        model: coordinator_model.clone(),
        default_system_prompt,
        context_window_tokens,
        max_output_tokens,
        thinking_budget,
        large_attachment_max_bytes,
        live_turns: live_turns.clone(),
        pending_attachments: pending_attachments.clone(),
        turn_control: turn_control.clone(),
        oidc,
        admin_oidc_audience: config.admin_oidc.as_ref().map(|c| c.audience.clone()),
        matrix,
        signed_webhook,
        health: health.clone(),
    });

    // G6: the agent launcher holds `Arc<TurnDeps>` and lives for the whole process (this binding is never dropped before `main` returns);
    // the gateway keeps only a `Weak`. Set BEFORE the listener serves, and a failed set aborts startup.
    let agent_launcher: Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher> =
        Arc::new(kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher::new(deps.clone()));

    // Spec §4.4: the workload gateway. `try_new` fails closed without a keyring
    // or broker URL; the live-turn set is the SAME Arc the turn loop registers into.
    let gateway_state = Arc::new(
        kubeclaw_coordinator::gateway::GatewayState::try_new(
            pool.clone(),
            policy.clone(),
            deps.keyring.clone(),
            live_turns.clone(),
            config.gateway.clone().with_default_model(&deps.model),
            &broker_bare_base_url,
        )?
        .with_capabilities(capabilities.clone())
        .with_health(health.clone())
        .with_catalog(Arc::new(catalog.clone()))
        .with_services(service_ctx.clone())
        .with_pending_attachments(pending_attachments.clone())
        .with_large_reads(large_reads.clone())
        .with_task_output_max_bytes(config.background.task_output_max_bytes)
        .with_token_reviewer(token_reviewer),
    );
    {
        let weak: std::sync::Weak<dyn kubeclaw_coordinator::turn::agent::launcher::AgentLauncher> =
            Arc::downgrade(&(agent_launcher.clone() as Arc<dyn kubeclaw_coordinator::turn::agent::launcher::AgentLauncher>));
        gateway_state.set_agents(weak).context("wiring the agent launcher into the gateway")?;
    }
    gateway_state.set_activity(turn_control.activity().clone());
    gateway_state.set_output_rules(output_rules.clone());
    // Bound inline: a bind failure aborts startup rather than leaving a
    // coordinator running with no gateway.
    let gateway_bind = config.gateway_bind;
    let gateway_listener = tokio::net::TcpListener::bind(gateway_bind)
        .await
        .with_context(|| format!("binding workload gateway listener on {gateway_bind}"))?;
    // Opt-in (`KUBECLAW_METRICS_BIND`), bound inline for the same reason: a configured listener that cannot bind is fatal.
    let metrics_listener = match config.metrics_bind {
        Some(bind) => Some(
            tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("binding metrics listener on {bind}"))?,
        ),
        None => None,
    };
    // Graceful shutdown (handler installed in `run_server`): stop accepting on
    // every listener and let in-flight HTTP exchanges finish, bounded by
    // `DRAIN_DEADLINE` (see the end of this function). gRPC sessions and
    // streams still open at the deadline are severed at exit, by design.
    serving.store(true, std::sync::atomic::Ordering::SeqCst);
    {
        let logged = shutdown.clone();
        tokio::spawn(async move {
            logged.wait().await;
            tracing::info!("shutdown signal received; draining");
        });
    }
    {
        // On shutdown `TurnControl::shutdown` refuses every NEW message (`turn_error`) and ends the
        // queued ones (`turn_error`); it does not touch a RUNNING turn. This task runs on its own,
        // concurrently with (not after) the gRPC drain below, so an `Inbound` that arrives during
        // `GRPC_SESSION_GRACE` is already refused with `turn_error`, not run.
        let tc = turn_control.clone();
        let s = shutdown.clone();
        tokio::spawn(async move {
            s.wait().await;
            tc.shutdown();
        });
    }
    let gateway_task = tokio::spawn(supervise_gateway(
        serve_gateway(gateway_listener, gateway_state, shutdown.clone()),
        shutdown.clone(),
        |code| std::process::exit(code),
    ));

    // Unsupervised by design: if this server exits with an error it is only logged below, so scraping stops but the coordinator keeps
    // running (the metrics are an observability aid, not worth taking the control plane down for).
    if let Some(listener) = metrics_listener {
        let s = shutdown.clone();
        tokio::spawn(async move {
            tracing::info!(bind = ?listener.local_addr().ok(), "metrics listening");
            if let Err(e) = kubeclaw_coordinator::net::serve_with_header_timeout(
                listener,
                kubeclaw_coordinator::metrics::router(),
                HEADER_READ_TIMEOUT,
                s,
            )
            .await
            {
                tracing::error!(error = %e, "metrics listener exited");
            }
        });
    }

    // (W2, review follow-up) Cloned before the move into `service` below --
    // the admin surface needs the SAME registry the gRPC service uses, so
    // a credential rotation/instance delete can revoke a live session.
    let registry_for_admin = registry.clone();
    // Spec 5.2: users store keys by chatting. The command is consumed regardless (P1); this enables storing.
    let service = ChannelServiceImpl::new(registry, deps.clone(), sink).with_secret_chat(Arc::new(
        kubeclaw_coordinator::secrets::chat::SecretChat::new(secret_writer.clone()),
    ));

    // L2/L5: this process's identity, and the heartbeat that keeps its running agent_run rows leased (stopped by `shutdown_agents`).
    tracing::info!(
        instance = %deps.background.instance_id(),
        agent_run_lease = ?deps.background.agent_lease(),
        "agent run instance id"
    );
    // The activity hub's retention sweep (docs/specs/2026-11-27-v2-activity.md section 4.2); stops with the hub.
    turn_control.activity().spawn_sweeper();
    // Picks up rule edits made through another replica or directly in the database.
    output_rules.spawn_refresher(pool.clone(), kubeclaw_coordinator::output_rules::REFRESH_EVERY);
    tokio::spawn(kubeclaw_coordinator::task::background::run_heartbeat(deps.background.clone(), pool.clone()));
    let background_for_shutdown = deps.background.clone();
    tokio::spawn(kubeclaw_coordinator::schedule::run_scheduler(deps));

    // G6c: the background capability prober (one initialize + tools/list per capability per ~30 s, or the test-only
    // KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS; stops on shutdown).
    tokio::spawn(
        kubeclaw_coordinator::capability::probe::run_capability_prober(
            pool.clone(),
            health.clone(),
            capabilities.clone(),
            keyring.clone(),
            kubeclaw_coordinator::capability::probe::ProbeConfig {
                interval: std::time::Duration::from_secs(config.capability_probe_interval_secs),
                ..kubeclaw_coordinator::capability::probe::ProbeConfig::default()
            },
            shutdown.clone(),
        ),
    );

    // M2d follow-ups #3: `inbound_seen` (Matrix/M7 dedupe) otherwise grows
    // without bound. Its own `pool` handle, not `deps.pool.clone()` through
    // `deps` -- this loop outlives no other subsystem's shutdown ordering
    // and has no other dependency on `TurnDeps`, so there is no reason to
    // couple it to that struct.
    tokio::spawn(run_inbound_pruner(pool.clone()));
    tokio::spawn(run_link_code_pruner(pool.clone()));
    tokio::spawn(kubeclaw_coordinator::turn::approval_row::run_approval_pruner(pool.clone()));

    // The admin REST API (architecture §8) -- a second listener alongside
    // the gRPC ChannelService below, its own `SqlPolicyEngine` handle (a
    // thin wrapper over a cloned `PgPool`, cheap to build a second of)
    // rather than sharing `deps.policy`'s: that field's declared type
    // (`Arc<dyn PolicyEngine + Send + Sync>`, see `turn::TurnDeps`'s doc
    // comment) doesn't unify with `AdminState::policy`'s bare
    // `Arc<dyn PolicyEngine>`, and there is no reason to fight that when a
    // second `Arc::new(..)` is one line.
    // Retries `deleting` services, and deletes the services / keys of users that no longer exist, backend first (spec 5.6).
    let _service_reaper = kubeclaw_coordinator::secrets::lifecycle::spawn_service_reaper(
        kubeclaw_coordinator::secrets::lifecycle::LifecycleDeps {
            pool: pool.clone(),
            writer: secret_writer.clone(),
        },
    );
    // #99: delivers principal-lifecycle events (disabled / enabled / erased) from the outbox to the capabilities that declare the hooks.
    let _lifecycle_worker = kubeclaw_coordinator::lifecycle::spawn_lifecycle_worker(
        kubeclaw_coordinator::lifecycle::LifecycleDeps {
            pool: pool.clone(),
            client: capabilities.clone(),
            keyring: Arc::new(keyring.clone()),
        },
        kubeclaw_coordinator::lifecycle::LIFECYCLE_TICK,
    );
    // docs/specs/2026-10-28-v2-task-complete-hook.md: delivers `kubeclaw.on_task_complete` events from the task-event outbox.
    let _task_event_worker = kubeclaw_coordinator::task::events::spawn_task_event_worker(
        kubeclaw_coordinator::task::events::TaskEventDeps {
            pool: pool.clone(),
            client: capabilities.clone(),
            keyring: Arc::new(keyring.clone()),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            identity_token_max_bytes: config.gateway.identity_token_max_bytes,
        },
        std::time::Duration::from_secs(config.task_event_tick_secs),
    );
    let admin_state = Arc::new(
        AdminState::new(
            Arc::new(kubeclaw_coordinator::auth::CompositeAuthenticator::new(
                Arc::new(LocalAuthenticator::new(pool.clone())),
                oidc_authenticator,
            )),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(catalog.clone()),
            registry_for_admin,
            keyring.clone(),
            turn_control.clone(),
            channel_verifiers,
            kubeclaw_coordinator::admin::AgentLimits {
                coordinator_model: coordinator_model.clone(),
                allowed_models: config.gateway.allowed_models.clone(),
                max_output_tokens,
                thinking_budget_tokens: thinking_budget,
            },
        )
        .with_background_max_seconds(config.background.max_deadline_seconds)
        .with_tool_scratch_max_mib(config.background.scratch_max_mib)
        .with_sandbox_warm_max_seconds(config.sandbox_warm_max_seconds)
        .with_volume_max_mib(config.volume_max_mib)
        .with_member_source(Arc::new(kubeclaw_coordinator::activity::roster::RosterMembers::new(
            pool.clone(),
            config.roster_max_age,
        )))
        .with_jobs(jobs_for_admin.clone())
        .with_tool_shm_max_mib(config.background.shm_max_mib)
        .with_egress_profiles(egress_profiles.clone())
        .with_channel_token_max_ttl_secs(config.channel_token_max_ttl_secs)
        .with_kubeclaw_namespace(if config.namespace.is_empty() {
            kubeclaw_coordinator::admin::DEFAULT_KUBECLAW_NAMESPACE.to_string()
        } else {
            config.namespace.clone()
        })
        .with_health(health.clone())
        .with_secrets(secret_writer.clone(), secrets_cfg.clone())
        .with_admin_oidc_audience(config.admin_oidc.as_ref().map(|c| c.audience.clone())),
    );
    let admin_bind = config.admin_bind;
    let admin_shutdown = shutdown.clone();
    let admin_tls = listener_tls.as_ref().map(|t| t.acceptor.clone());
    let admin_task = tokio::spawn(async move {
        if let Err(e) = serve_admin(admin_bind, admin_state, admin_shutdown, admin_tls).await {
            tracing::error!(error = %e, "admin REST server exited");
        }
    });

    // The attachment blob upload server (spec A3) -- a third listener,
    // alongside admin REST above and gRPC ChannelService below, on the
    // bind address `CoordinatorConfig::blob_bind` has declared since M2a
    // with nothing behind it until now.
    let blob_state = Arc::new(
        BlobState::new(pool.clone())
            .with_large_attachment_max_bytes(large_attachment_max_bytes)
            .with_large_reads(large_reads.clone())
            .with_channel_token_minting(
                keyring.clone(),
                Arc::new(catalog.clone()),
                config.channel_token_max_ttl_secs,
            ),
    );
    let blob_bind = config.blob_bind;
    let blob_shutdown = shutdown.clone();
    let blob_tls = listener_tls.as_ref().map(|t| t.acceptor.clone());
    let blob_task = tokio::spawn(async move {
        if let Err(e) = serve_blob(blob_bind, blob_state, readiness, blob_shutdown, blob_tls).await {
            tracing::error!(error = %e, "blob upload server exited");
        }
    });

    tracing::info!(bind = %config.grpc_bind, namespace = %config.namespace, "kubeclaw-coordinator starting");
    // The gRPC surface is one long-lived bidi `Session` stream per channel
    // adapter, which never finishes on its own, so waiting for streams to end
    // would burn the whole drain deadline on every rollout. The server stops
    // accepting (GOAWAY) at once; sessions get `GRPC_SESSION_GRACE` to wind
    // down and are then severed (adapters reconnect, as after any restart).
    // Standard gRPC health service (grpc.health.v1) for the kubelet's grpc probe: SERVING from
    // here on, since every dependency the listener needs was initialised above.
    let (mut health_reporter, health_service) = tonic_health::server::health_reporter();
    health_reporter
        .set_serving::<ChannelServiceServer<ChannelServiceImpl>>()
        .await;
    let mut grpc_builder = Server::builder();
    if let Some(t) = &listener_tls {
        grpc_builder = grpc_builder
            .tls_config(t.grpc.clone())
            .context("configuring gRPC listener TLS")?;
    }
    let grpc = grpc_builder
        .http2_keepalive_interval(Some(GRPC_HTTP2_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(GRPC_HTTP2_KEEPALIVE_TIMEOUT))
        .tcp_keepalive(Some(GRPC_TCP_KEEPALIVE))
        .add_service(health_service)
        .add_service(kubeclaw_coordinator::channel::channel_server(service))
        .serve_with_shutdown(config.grpc_bind, shutdown.clone().wait());
    match kubeclaw_broker::shutdown::with_deadline(grpc, shutdown.clone(), GRPC_SESSION_GRACE).await
    {
        Ok(served) => served?,
        Err(_) => tracing::info!(
            grace = ?GRPC_SESSION_GRACE,
            "gRPC sessions still open after the grace period; severing them"
        ),
    }
    // The HTTP listeners (admin, blob, gateway) drain their in-flight
    // requests. Nothing here waits for TURNS: a running turn (channel-driven or a detached
    // scheduled one) is cut at process exit with NO OutboundEnd, queued messages were already
    // ended `turn_error` by `TurnControl::shutdown` (above), and adapters replay what they
    // never saw an End for (at-least-once before start, spec D4). Background tasks
    // (scheduler, pruner, ...) hold no state that needs flushing -- every turn/schedule write
    // is already committed to Postgres -- so process exit ends them.
    let drain = async {
        let _ = tokio::join!(admin_task, blob_task, gateway_task);
    };
    // Hitting the deadline is normal (long streams outlive it by design):
    // warn and exit 0, severing whatever is left.
    // (Test-only: KUBECLAW_DRAIN_DEADLINE_SECS shortens it; see
    // `shutdown::drain_deadline`.)
    let deadline = drain_deadline();
    match kubeclaw_broker::shutdown::with_deadline(drain, shutdown, deadline).await {
        Ok(()) => tracing::info!("shutdown complete"),
        Err(e) => tracing::warn!(
            deadline = ?deadline,
            "{e}; severing remaining connections"
        ),
    }
    // L11: the background subagent runs are stopped without a write, then this process's leases are released, so the next process
    // recovers their rows on its first pass instead of one lease later.
    background_for_shutdown.shutdown_agents(&pool).await;
    Ok(())
}

/// Serves the admin REST API (architecture §8) on its own bind address --
/// via `net::serve_with_header_timeout` rather than a plain `axum::serve`
/// loop (F1 follow-up: `axum::serve` doesn't expose hyper's
/// `header_read_timeout`, see that function's doc comment). The
/// whole-request timeout itself is wired inside `admin_router` from
/// `AdminState::request_timeout`.
async fn serve_admin(
    bind: std::net::SocketAddr,
    state: Arc<AdminState>,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> anyhow::Result<()> {
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding admin REST listener on {bind}"))?;
    tracing::info!(%bind, "admin REST API listening");
    kubeclaw_coordinator::net::serve_maybe_tls(listener, app, HEADER_READ_TIMEOUT, shutdown, tls)
        .await
        .context("serving admin REST API")?;
    Ok(())
}

/// Serves the attachment blob upload server (spec A3) on its own bind
/// address -- the port M2a's manifest always declared but nothing ever
/// listened on (`CoordinatorConfig::blob_bind`'s doc comment). Via
/// `net::serve_with_header_timeout`, same reasoning as `serve_admin`
/// above; the whole-request timeout and concurrency cap are wired inside
/// `blob_router` from `BlobState`'s fields.
async fn serve_blob(
    bind: std::net::SocketAddr,
    state: Arc<BlobState>,
    readiness: kubeclaw_coordinator::readiness::Readiness,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> anyhow::Result<()> {
    // `/readyz` merges outside the router's timeout and concurrency layers, like the `/healthz` already merged by `blob_router`.
    let app = kubeclaw_coordinator::blob_router(state).merge(kubeclaw_coordinator::net::readyz_router(readiness));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding blob upload listener on {bind}"))?;
    tracing::info!(%bind, "attachment blob upload server listening");
    kubeclaw_coordinator::net::serve_maybe_tls(listener, app, HEADER_READ_TIMEOUT, shutdown, tls)
        .await
        .context("serving attachment blob upload server")?;
    Ok(())
}

/// The gateway is a startup invariant (a bind failure aborts startup), so it must
/// not die silently afterwards either: when `serve` returns for any reason, log and
/// call `exit(1)` so Kubernetes restarts the pod. `exit` is injected for tests.
/// An `Ok` return is only legitimate once graceful shutdown has been requested
/// (the drain finished); before that it is as fatal as an `Err`.
async fn supervise_gateway(
    serve: impl std::future::Future<Output = anyhow::Result<()>>,
    shutdown: Shutdown,
    exit: impl FnOnce(i32),
) {
    let result = serve.await;
    if matches!(result, Ok(())) && shutdown.is_triggered() {
        return;
    }
    match result {
        Err(e) => {
            tracing::error!(error = %e, "workload gateway exited; terminating the coordinator")
        }
        Ok(()) => tracing::error!("workload gateway stopped serving; terminating the coordinator"),
    }
    exit(1);
}

/// Serves the workload gateway (spec §4.4) on its own bind address, same
/// shape as `serve_blob`.
async fn serve_gateway(
    listener: tokio::net::TcpListener,
    state: Arc<kubeclaw_coordinator::gateway::GatewayState>,
    shutdown: Shutdown,
) -> anyhow::Result<()> {
    let app = kubeclaw_coordinator::gateway::router(state);
    tracing::info!(bind = ?listener.local_addr().ok(), "workload gateway listening");
    kubeclaw_coordinator::net::serve_with_header_timeout(
        listener,
        app,
        HEADER_READ_TIMEOUT,
        shutdown,
    )
    .await
    .context("serving workload gateway")?;
    Ok(())
}

// ---------- seed-e2e-fixture ----------

/// Test-only surface (Task 10) -- never used by a real install. Creates the
/// minimal identity/RBAC/registry state a turn needs: a channel instance
/// with a fresh credential, a principal linked to it, grants on the named
/// tools (and the credentials they declare), and the tool_manifest rows
/// themselves.
#[derive(Parser, Debug)]
struct SeedFixtureArgs {
    /// Test-only: set ONLY to rewrite the channel type's scheme; only `none` and `adapter_attested` are seeded.
    #[arg(long)]
    verification: Option<String>,
    #[arg(long)]
    database_url: String,
    #[arg(long)]
    channel_instance_id: String,
    #[arg(long)]
    channel_type: String,
    #[arg(long)]
    principal_username: String,
    /// May be repeated; each names a tool_manifest.name or a coordinator
    /// built-in tool name (e.g. `kubeclaw/schedule_turn`) to grant `invoke`
    /// on, to both the principal and the channel instance's ceiling.
    #[arg(long = "grant-tool")]
    grant_tool: Vec<String>,
    /// `<name>:<image ref>:<catalog credential id>`, repeatable. `name`
    /// never contains ':' (tool_manifest's own naming rule); `image ref`
    /// may (a tag, e.g. `tool-http-get:e2e`), so this is parsed by taking
    /// the first ':' as the name/rest split and the *last* ':' in the rest
    /// as the image/credential-id split.
    #[arg(long = "register-tool")]
    register_tool: Vec<String>,
    /// `<name>:<endpoint>:<hooks>`, repeatable, for a `capability_manifest`
    /// row (Task 8). `endpoint` is a full URL and may itself contain ':'
    /// (e.g. `http://capability-echo:8080/mcp`), so this is split the same
    /// way `--register-tool` is: first ':' splits off `name`, LAST ':'
    /// splits off `hooks` (a comma-separated list of `kubeclaw/`-prefixed
    /// reserved names, or empty for a capability with no hooks), and
    /// whatever remains in the middle is the endpoint untouched.
    #[arg(long = "register-capability")]
    register_capability: Vec<String>,
    /// A raw `<verb-scope>:<name>` resource string (e.g. `capability:echo`),
    /// repeatable, granted `invoke` on directly with no prefix added --
    /// unlike `--grant-tool`, which always formats its argument as
    /// `tool:<name>`. Exists because a fixture needs to grant resources
    /// `--grant-tool` cannot name (a capability, a credential, ...).
    #[arg(long = "grant")]
    grant: Vec<String>,
    /// `<name>:<json>`, repeatable. Overrides the `resources` JSONB column
    /// (default `{}`, matching every tool this fixture registers before
    /// this flag existed) for a tool already named in a `--register-tool`
    /// entry -- e.g. `oom_http_get:{"limits":{"memory":"16Mi"}}` to give one
    /// fixture tool a tiny memory limit. `k8s.rs`'s `build_job_spec` splices
    /// this column straight into the Job's container `resources` verbatim
    /// (an unvalidated JSONB passthrough), so this is a real k8s resource
    /// limit, not a simulated one. `name` never contains ':' (tool_manifest's
    /// own naming rule, `^[a-z0-9_]+$`), so a single first-':' split is
    /// enough even though the JSON value itself may contain many.
    #[arg(long = "register-tool-resources")]
    register_tool_resources: Vec<String>,
    /// Tool names (already named in a `--register-tool` entry) to mark
    /// `needs_workspace = true` -- a separate flag rather than a third
    /// `:`-delimited field on `--register-tool`, since only e2e
    /// fixtures for THIS milestone need it and every existing
    /// `--register-tool` caller is unaffected.
    #[arg(long = "workspace-tool")]
    workspace_tool: Vec<String>,
    /// TEST-ONLY (spec §13 C9). `<capability name>:<uses json>`, repeatable.
    /// Sets `capability_manifest.uses` (docs/specs/2026-10-02-v2-capability-composition.md
    /// §4.2) for a capability named in a `--register-capability` entry, e.g.
    /// `summarise:{"llm":true}`. Absent = the empty default. Applied on
    /// conflict too, so a re-seed always replaces a previous run's `uses`.
    #[arg(long = "capability-uses")]
    capability_uses: Vec<String>,
    /// TEST-ONLY. `<capability name>:<tool,tool|*>`, repeatable. Sets
    /// `capability_manifest.approval_tools` (docs/specs/2026-10-22-v2-tool-approval.md)
    /// for a capability named in a `--register-capability` entry. Absent = empty.
    /// Applied on conflict too.
    #[arg(long = "capability-approval-tools")]
    capability_approval_tools: Vec<String>,
    /// TEST-ONLY (spec §13 C9). Same, for `tool_manifest.uses` and a
    /// `--register-tool` entry.
    #[arg(long = "tool-uses")]
    tool_uses: Vec<String>,
    /// TEST-ONLY. `<capability name>:<identity_claims json>`, repeatable. Sets
    /// `capability_manifest.identity_claims` (docs/specs/2026-10-04-v2-principal-claims.md
    /// §3.2) for a capability named in a `--register-capability` entry, e.g.
    /// `echo:{"username":true,"groups":{"prefixes":["auth"]}}`. Absent = NULL (declares
    /// nothing). Applied on conflict too, so a re-seed replaces a previous run's declaration.
    #[arg(long = "capability-identity-claims")]
    capability_identity_claims: Vec<String>,
    /// TEST-ONLY. Same, for `tool_manifest.identity_claims` and a `--register-tool` entry.
    #[arg(long = "tool-identity-claims")]
    tool_identity_claims: Vec<String>,
    /// TEST-ONLY. `<tool name>:<deadline_seconds>`, repeatable: sets `tool_manifest.background_deadline_seconds` for a
    /// `--register-tool` entry (G5c). Absent = NULL (a foreground tool). Applied on conflict too, so a re-seed replaces it.
    #[arg(long = "tool-background")]
    tool_background: Vec<String>,
}

/// TEST-ONLY. `<tool name>:<deadline_seconds>` with the deadline in `1..=604800` (the admin route's range).
fn parse_background_override(spec: &str) -> anyhow::Result<(String, i32)> {
    let (name, secs) = spec.split_once(':').with_context(|| {
        format!("--tool-background must be <name>:<deadline_seconds>, got {spec:?}")
    })?;
    anyhow::ensure!(
        !name.is_empty(),
        "--tool-background has an empty name in {spec:?}"
    );
    let secs: i32 = secs.parse().with_context(|| {
        format!("--tool-background deadline for {name:?} is not an integer: {secs:?}")
    })?;
    anyhow::ensure!(
        (1..=604_800).contains(&secs),
        "--tool-background deadline for {name:?} must be within 1..=604800, got {secs}"
    );
    Ok((name.to_string(), secs))
}

/// TEST-ONLY. The `background_deadline_seconds` to seed for each registered name: the last matching override, else
/// `None` (SQL NULL, a foreground tool). Errors if an override names something not registered.
fn resolve_background(
    specs: &[String],
    registered: &[&str],
    flag: &str,
) -> anyhow::Result<Vec<Option<i32>>> {
    let overrides = specs
        .iter()
        .map(|s| parse_background_override(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    for (name, _) in &overrides {
        anyhow::ensure!(
            registered.contains(&name.as_str()),
            "{flag} names {name:?}, which this call did not register"
        );
    }
    Ok(registered
        .iter()
        .map(|n| {
            overrides
                .iter()
                .rev()
                .find(|(o, _)| o == n)
                .map(|(_, v)| *v)
        })
        .collect())
}

/// TEST-ONLY. `<name>:<json>`; the JSON must be an object that deserializes as
/// `IdentityClaimsDecl` (shape only: this binary has no access to the admin route's
/// semantic check, and a stored `groups: {}` discloses nothing, never everything).
fn parse_identity_claims_override(spec: &str) -> anyhow::Result<(String, serde_json::Value)> {
    let (name, json) = spec.split_once(':').with_context(|| {
        format!("--capability-identity-claims/--tool-identity-claims must be <name>:<json>, got {spec:?}")
    })?;
    let value: serde_json::Value =
        serde_json::from_str(json).with_context(|| format!("identity_claims json for {name:?}"))?;
    if !value.is_object() {
        anyhow::bail!("identity_claims for {name:?} must be a JSON object");
    }
    let decl: kubeclaw_store::registry::IdentityClaimsDecl = serde_json::from_value(value.clone())
        .with_context(|| {
            format!("identity_claims for {name:?} does not match the declaration shape")
        })?;
    // Parity with the admin put's semantic check (`admin::validation::identity_claims_errors`,
    // spec §4.5; that module is private to the library): a `groups` filter with neither
    // key is refused, so the seed cannot store a declaration the admin route would reject.
    if let Some(kubeclaw_store::registry::GroupsDecl::Filter(f)) = &decl.groups {
        anyhow::ensure!(
            f.prefixes.is_some() || f.sources.is_some(),
            "identity_claims.groups for {name:?} is an object with neither prefixes nor sources; use true for an unfiltered declaration"
        );
    }
    Ok((name.to_string(), value))
}

/// TEST-ONLY. The `identity_claims` JSON to seed for each registered name: the matching
/// override, else `None` (SQL NULL). Errors if an override names something not registered.
fn resolve_identity_claims(
    specs: &[String],
    registered: &[&str],
    flag: &str,
) -> anyhow::Result<Vec<Option<serde_json::Value>>> {
    let overrides = specs
        .iter()
        .map(|s| parse_identity_claims_override(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    for (name, _) in &overrides {
        anyhow::ensure!(
            registered.contains(&name.as_str()),
            "{flag} names {name:?}, which this call did not register"
        );
    }
    Ok(registered
        .iter()
        .map(|n| {
            overrides
                .iter()
                .rev()
                .find(|(o, _)| o == n)
                .map(|(_, v)| v.clone())
        })
        .collect())
}

/// TEST-ONLY. `<name>:<json>`; the JSON must be an object that deserializes
/// as `Uses`.
fn parse_uses_override(spec: &str) -> anyhow::Result<(String, serde_json::Value)> {
    let (name, json) = spec.split_once(':').with_context(|| {
        format!("--capability-uses/--tool-uses must be <name>:<json>, got {spec:?}")
    })?;
    let value: serde_json::Value =
        serde_json::from_str(json).with_context(|| format!("uses json for {name:?}"))?;
    if !value.is_object() {
        anyhow::bail!("uses for {name:?} must be a JSON object");
    }
    let _: kubeclaw_store::registry::Uses =
        serde_json::from_value(value.clone()).with_context(|| {
            format!("uses for {name:?} must match {{\"llm\": bool, \"embeddings\": bool, \"chat\": bool, \"tasks\": bool, \"capabilities\": [..]}}")
        })?;
    Ok((name.to_string(), value))
}

/// TEST-ONLY. Resolves the `uses` JSON to seed for each registered name:
/// the matching override, else the empty default. Errors if an override
/// names something that was not registered in this same call.
fn resolve_uses(
    specs: &[String],
    registered: &[&str],
    flag: &str,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let overrides = specs
        .iter()
        .map(|s| parse_uses_override(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    for (name, _) in &overrides {
        anyhow::ensure!(
            registered.contains(&name.as_str()),
            "{flag} names {name:?}, which this call did not register"
        );
    }
    Ok(registered
        .iter()
        .map(|n| {
            overrides
                .iter()
                .rev()
                .find(|(o, _)| o == n)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| serde_json::json!({"llm": false, "capabilities": []}))
        })
        .collect())
}

/// TEST-ONLY. `<name>:<tool,tool|*>`; items obey the manifest schema (`*` or `[A-Za-z0-9_-]{1,64}`),
/// no duplicates, at most 64.
fn parse_approval_tools_override(spec: &str) -> anyhow::Result<(String, Vec<String>)> {
    let (name, list) = spec
        .split_once(':')
        .with_context(|| format!("--capability-approval-tools must be <name>:<tool,tool|*>, got {spec:?}"))?;
    let items: Vec<String> = list.split(',').map(|i| i.trim().to_string()).collect();
    anyhow::ensure!(items.len() <= 64, "approval tools for {name:?}: at most 64 items");
    for (n, i) in items.iter().enumerate() {
        let ok = i == "*" || ((1..=64).contains(&i.len()) && i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        anyhow::ensure!(ok, "approval tools for {name:?}: bad item {i:?}");
        anyhow::ensure!(!items[..n].contains(i), "approval tools for {name:?}: duplicate item {i:?}");
    }
    Ok((name.to_string(), items))
}

/// TEST-ONLY. The `approval_tools` to seed per registered capability: the matching override, else empty.
fn resolve_approval_tools(specs: &[String], registered: &[&str]) -> anyhow::Result<Vec<serde_json::Value>> {
    let overrides = specs
        .iter()
        .map(|s| parse_approval_tools_override(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    for (name, _) in &overrides {
        anyhow::ensure!(
            registered.contains(&name.as_str()),
            "--capability-approval-tools names {name:?}, which this call did not register"
        );
    }
    Ok(registered
        .iter()
        .map(|n| {
            overrides
                .iter()
                .rev()
                .find(|(o, _)| o == n)
                .map(|(_, v)| serde_json::json!(v))
                .unwrap_or_else(|| serde_json::json!([]))
        })
        .collect())
}

struct ParsedTool {
    name: String,
    image: String,
    credential_id: String,
}

fn parse_register_tool(spec: &str) -> anyhow::Result<ParsedTool> {
    let (name, rest) = spec.split_once(':').with_context(|| {
        format!("--register-tool must be name:image:credential_id, got {spec:?}")
    })?;
    let (image, credential_id) = rest.rsplit_once(':').with_context(|| {
        format!("--register-tool must be name:image:credential_id, got {spec:?}")
    })?;
    Ok(ParsedTool {
        name: name.to_string(),
        image: image.to_string(),
        credential_id: credential_id.to_string(),
    })
}

/// GATE8 debug: `--register-tool name:image:` (a trailing empty
/// `credential_id`) is this fixture's sentinel for "this tool needs no
/// credential" -- the first e2e tool (`tool-workspace-read`, docs/specs/
/// 2026-09-30-v2-tool-attachments.md) that never calls the broker at all.
/// Before this fix, that empty string was stored verbatim as the tool's
/// ONE credential (`vec![""]`), not as "zero credentials" (`vec![]`) --
/// indistinguishable, to every downstream reader of `tool_manifest.
/// credentials`, from a tool that genuinely declares a credential whose id
/// happens to be empty. `resolve_base_url_envs` (jobs/k8s.rs) then looks
/// up `""` in the broker catalog on every dispatch, finds no entry (no
/// catalog id is ever empty), and bails -- turning every call to such a
/// tool into an opaque turn_error. The real admin `PUT /tool` route can
/// never produce this: `admin::validation::unknown_credential_ids` already
/// rejects any credential id absent from the catalog, including `""`,
/// before the row is ever written -- this seed command is the only writer
/// that bypasses that check (it talks to the database directly, gated
/// behind `KUBECLAW_ALLOW_SEED_FIXTURE`). So the fix belongs here, not in
/// production code: an empty `credential_id` means zero credentials, full
/// stop.
fn tool_manifest_credentials(credential_id: &str) -> Vec<String> {
    if credential_id.is_empty() {
        Vec::new()
    } else {
        vec![credential_id.to_string()]
    }
}

struct ParsedToolResources {
    name: String,
    resources_json: String,
}

/// `name` split off the first `:`; everything after is the JSON value
/// verbatim (it may itself contain many `:`, e.g. `{"limits":{"memory":
/// "16Mi"}}`). Validated as real JSON here, at parse time -- a malformed
/// fixture argument must fail loudly with the CLI's own error path, not
/// surface later as an opaque Postgres `invalid input syntax for type
/// json` from deep inside a transaction.
fn parse_register_tool_resources(spec: &str) -> anyhow::Result<ParsedToolResources> {
    let (name, json) = spec
        .split_once(':')
        .with_context(|| format!("--register-tool-resources must be name:json, got {spec:?}"))?;
    serde_json::from_str::<serde_json::Value>(json).with_context(|| {
        format!("--register-tool-resources value for '{name}' is not valid JSON: {json:?}")
    })?;
    Ok(ParsedToolResources {
        name: name.to_string(),
        resources_json: json.to_string(),
    })
}

struct ParsedCapability {
    name: String,
    endpoint: String,
    hooks: Vec<String>,
}

fn parse_register_capability(spec: &str) -> anyhow::Result<ParsedCapability> {
    let (name, rest) = spec.split_once(':').with_context(|| {
        format!("--register-capability must be name:endpoint:hooks, got {spec:?}")
    })?;
    let (endpoint, hooks) = rest.rsplit_once(':').with_context(|| {
        format!("--register-capability must be name:endpoint:hooks, got {spec:?}")
    })?;
    let hooks = hooks
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .collect();
    Ok(ParsedCapability {
        name: name.to_string(),
        endpoint: endpoint.to_string(),
        hooks,
    })
}

async fn run_seed_e2e_fixture(args: SeedFixtureArgs) -> anyhow::Result<()> {
    let explicit = args
        .verification
        .as_deref()
        .map(kubeclaw_store::Verification::from_db_str)
        .transpose()
        .context("--verification")?;
    if let Some(v) = explicit {
        if !matches!(
            v,
            kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested
        ) {
            anyhow::bail!("--verification: seed-e2e-fixture only seeds none and adapter_attested");
        }
    }
    let ceiling_role = if matches!(
        explicit,
        Some(kubeclaw_store::Verification::AdapterAttested)
    ) {
        "attested-ceiling"
    } else {
        "unverified-ceiling"
    };
    let register_tools = args
        .register_tool
        .iter()
        .map(|s| parse_register_tool(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let register_capabilities = args
        .register_capability
        .iter()
        .map(|s| parse_register_capability(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let tool_resources_overrides = args
        .register_tool_resources
        .iter()
        .map(|s| parse_register_tool_resources(s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let tool_uses = resolve_uses(
        &args.tool_uses,
        &register_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        "--tool-uses",
    )?;
    let capability_uses = resolve_uses(
        &args.capability_uses,
        &register_capabilities
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        "--capability-uses",
    )?;
    let capability_approval_tools = resolve_approval_tools(
        &args.capability_approval_tools,
        &register_capabilities
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
    )?;
    let tool_identity_claims = resolve_identity_claims(
        &args.tool_identity_claims,
        &register_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        "--tool-identity-claims",
    )?;
    let tool_background = resolve_background(
        &args.tool_background,
        &register_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        "--tool-background",
    )?;
    let capability_identity_claims = resolve_identity_claims(
        &args.capability_identity_claims,
        &register_capabilities
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        "--capability-identity-claims",
    )?;

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&args.database_url)
        .await
        .context("connecting to Postgres")?;

    // High-entropy, machine-generated bearer credential -- see
    // `channel::auth::verify_channel_credential`'s doc comment for why this
    // is compared (not stored) as plaintext.
    let credential = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    let mut tx = pool
        .begin()
        .await
        .context("beginning seed-e2e-fixture transaction")?;

    // Idempotent re-seed: this command is re-run against the same database
    // by every e2e suite invocation (not just once against a fresh one), so
    // a prior run's rows for this exact channel_instance_id/
    // principal_username must be torn down first, or the channel_instance
    // insert below hits its primary key. Scoped narrowly to what THIS
    // fixture created:
    //   - `role` rows via their `role_binding` to this channel_instance
    //     (every role `grant_resource` creates is bound to both the
    //     channel_instance and the user, per its own doc comment), which
    //     cascades their `role_permission` and `role_binding` rows too.
    //   - the `user` row, which cascades its `identity` row.
    //   - the `channel_instance` row itself -- nothing holds a real FK to
    //     it any more (migration 0008 dropped schedule's), so this is safe
    //     on its own.
    // `tool_manifest` rows are left to their existing `ON CONFLICT DO
    // NOTHING` below: this fixture never changes a tool's definition
    // between runs, so there is nothing to reconcile there.
    sqlx::query(
        "DELETE FROM role WHERE id IN ( \
             SELECT role_id FROM role_binding \
             WHERE subject_kind = 'channel_instance' AND subject_id = $1 \
         )",
    )
    .bind(&args.channel_instance_id)
    .execute(&mut *tx)
    .await
    .context("clearing prior e2e-fixture roles for this channel_instance")?;

    sqlx::query(r#"DELETE FROM "user" WHERE username = $1"#)
        .bind(&args.principal_username)
        .execute(&mut *tx)
        .await
        .context("clearing prior e2e-fixture user")?;

    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(&args.channel_instance_id)
        .execute(&mut *tx)
        .await
        .context("clearing prior e2e-fixture channel_instance")?;

    // Ruling 9: only an explicit --verification rewrites an existing manifest's scheme (the web/matrix/signed e2e seeds rely on
    // a pre-existing manifest being left alone).
    let manifest_sql = if explicit.is_some() {
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, 'brokered', $4, '{}'::jsonb, $3) \
         ON CONFLICT (type) DO UPDATE SET verification = EXCLUDED.verification"
    } else {
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, 'brokered', $4, '{}'::jsonb, $3) \
         ON CONFLICT (type) DO NOTHING"
    };
    sqlx::query(manifest_sql)
        .bind(&args.channel_type)
        .bind(format!(
            "registry.example/kubeclaw-channel-{}@sha256:{}",
            args.channel_type,
            "0".repeat(64)
        ))
        // ponytail: empty, per task-1's controller ruling -- later tasks decide
        // the e2e-fixture allowed_entries contents.
        .bind(Vec::<String>::new())
        .bind(explicit.map_or("none", |v| v.as_db_str()))
        .execute(&mut *tx)
        .await
        .context("inserting channel_manifest")?;

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(&args.channel_instance_id)
    .bind(&args.channel_type)
    .bind(kubeclaw_store::registry::hash_credential(&credential))
    .execute(&mut *tx)
    .await
    .with_context(|| {
        format!(
            "inserting channel_instance '{}' -- does it already exist?",
            args.channel_instance_id
        )
    })?;

    // Native identity is fixed, not a CLI argument: `resolve_principal`
    // (crates/store/src/lib.rs) looks up ('channel:<instance_id>',
    // native_identity), and every test-fixture channel instance created by
    // this command carries exactly one linked identity, so there is
    // nothing for a second, differently-named identity to disambiguate.
    // e2e/tests/support::seed_e2e_fixture and turn.rs's POST bodies both
    // hardcode the matching "user": "e2e-user" for this same reason.
    const FIXED_NATIVE_IDENTITY: &str = "e2e-user";

    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(&args.principal_username)
    .fetch_one(&mut *tx)
    .await
    .with_context(|| {
        format!(
            "inserting user '{}' -- does it already exist?",
            args.principal_username
        )
    })?;

    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{}", args.channel_instance_id))
        .bind(FIXED_NATIVE_IDENTITY)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .context("inserting identity")?;

    for (((tool, uses), claims), background) in register_tools
        .iter()
        .zip(&tool_uses)
        .zip(&tool_identity_claims)
        .zip(&tool_background)
    {
        // Named override (--register-tool-resources) if this tool has one,
        // else the same `{}` every fixture-registered tool got before that
        // flag existed.
        let resources_json = tool_resources_overrides
            .iter()
            .find(|r| r.name == tool.name)
            .map(|r| r.resources_json.as_str())
            .unwrap_or("{}");
        // `--workspace-tool` (docs/specs/2026-09-30-v2-tool-attachments.md,
        // task-5 fix round 1, finding 3): `needs_workspace` is bound
        // explicitly on every seed, in BOTH directions, via `ON CONFLICT
        // ... DO UPDATE` rather than a one-directional follow-up `UPDATE`
        // after an `ON CONFLICT DO NOTHING` insert. The original shape
        // could only ever flip a row to `true` and never back to `false`,
        // so two e2e tests sharing one Postgres (`broker_and_coordinator`'s
        // `OnceLock`) and reusing the SAME tool name with different
        // `--workspace-tool` membership would leak whichever value ran
        // first, regardless of libtest's run order. This upsert makes
        // every seed call's own `needs_workspace` the ground truth for
        // that name, independent of what any earlier seed call left
        // behind.
        let needs_workspace = args.workspace_tool.iter().any(|n| n == &tool.name);
        // GATE8 fix-round review: also refresh `credentials` on conflict
        // (mirroring the `capability_manifest` upsert a few blocks below,
        // which already does `DO UPDATE SET endpoint = EXCLUDED.endpoint,
        // hooks = EXCLUDED.hooks`), not just `needs_workspace`. Without
        // this, a row poisoned by a pre-fix seed run -- or any future seed
        // call that changes a tool's credential id across runs -- never
        // self-heals when the (now-fixed) command re-seeds the same tool
        // name; this debug session's own `tool_workspace_read`/`_plain`
        // rows needed a manual `UPDATE` to clear exactly because of this
        // gap.
        // the seed never declares reporting (a test sets it directly); resetting it on conflict keeps a re-seed valid after a
        // killed run (P18)
        sqlx::query(
            "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, background_deadline_seconds) \
             VALUES ($1, $2, $3, '{}'::jsonb, $4, $5::jsonb, 30, $6, $7, $8, $9) \
             ON CONFLICT (name) DO UPDATE SET needs_workspace = EXCLUDED.needs_workspace, \
             credentials = EXCLUDED.credentials, uses = EXCLUDED.uses, \
             identity_claims = EXCLUDED.identity_claims, \
             background_deadline_seconds = EXCLUDED.background_deadline_seconds, \
             background_reporting = false",
        )
        .bind(&tool.name)
        .bind(&tool.image)
        .bind(format!("e2e fixture tool {}", tool.name))
        .bind(tool_manifest_credentials(&tool.credential_id))
        .bind(resources_json)
        .bind(needs_workspace)
        // TEST-ONLY `--tool-uses` (F19): applied on conflict too.
        .bind(uses)
        // TEST-ONLY --tool-identity-claims: applied on conflict too, so omitting the flag
        // CLEARS a previous run's declaration.
        .bind(claims)
        // TEST-ONLY --tool-background (G5c): applied on conflict too; omitted = NULL (foreground).
        .bind(background)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("inserting tool_manifest '{}'", tool.name))?;
    }

    for tool_name in &args.grant_tool {
        grant_resource(
            &mut tx,
            &args.channel_instance_id,
            user_id,
            &format!("tool:{tool_name}"),
            ceiling_role,
        )
        .await?;
    }
    // One hop: `invoke` on `credential:<id>` for every credential a
    // GRANTED tool's matching --register-tool declares (M2a spec §5.4's
    // stated equivalence between "who can use the tool" and "who can
    // spend the credential it needs"). GATE8 debug: skipped when the tool
    // has no credential -- granting `credential:` (an empty resource
    // name) is not merely useless, it is actively harmful: `grant_resource`
    // also widens the GLOBAL `unverified-ceiling` role with whatever
    // resource it is given, and `credential:` fails
    // `kubeclaw_store::rbac::valid_resource_string` (empty name), so this
    // seed command would otherwise permanently poison that one shared row
    // for every later test in the same database that fetches and
    // re-submits `unverified-ceiling`'s permission set (its own
    // GET-then-PUT admin round trip then fails with "not a valid resource
    // string" for a reason that has nothing to do with what that test is
    // checking). GATE8 fix-round review: "has no credential" is tested via
    // `tool_manifest_credentials` itself (the same function whose own
    // empty-vec result is what makes granting pointless), not a second,
    // independent `.is_empty()` spelling of the same concept -- one place
    // defines what "no credential" means for this seed command.
    for tool in &register_tools {
        let has_credential = !tool_manifest_credentials(&tool.credential_id).is_empty();
        if args.grant_tool.iter().any(|t| t == &tool.name) && has_credential {
            grant_resource(
                &mut tx,
                &args.channel_instance_id,
                user_id,
                &format!("credential:{}", tool.credential_id),
                ceiling_role,
            )
            .await?;
        }
    }

    // `capability_manifest` rows (Task 8). `image` needs no real digest --
    // the turn loop's visible-tool-list step only reads `name`, `endpoint`
    // and `hooks` (crates/store/src/capability.rs) -- but the table's own
    // CHECK constraint (0003_registry.sql) still requires a well-formed
    // `@sha256:` reference, so a synthetic one satisfies it exactly the way
    // the channel_manifest insert above already does for `image`.
    // `ON CONFLICT ... DO UPDATE`, not `DO NOTHING`: unlike a registered
    // tool's definition, a re-seeded capability's endpoint/hooks are
    // exactly what THIS run's fixture wants to be true, and a prior run's
    // stale hooks list must not silently linger. The same goes for a prior
    // run's `hook_config` (#122 #123), which this flag cannot express: reset.
    for (((cap, uses), claims), approval) in register_capabilities
        .iter()
        .zip(&capability_uses)
        .zip(&capability_identity_claims)
        .zip(&capability_approval_tools)
    {
        // The env-gated (`KUBECLAW_ALLOW_SEED_FIXTURE=1`), TEST-ONLY, operator-trusted writer of `capability_manifest`: it is exempt from
        // the `admin:roles` check that guards every admin write path to a mandatory (`scope: "all"`) hook, and its `ON CONFLICT` resets
        // `hook_config` (so it can clear an `all` scope). docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.3.
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, identity_claims, approval_tools) \
             VALUES ($1, $2, $3, '{}'::text[], $4, $5, $6, $7) \
             ON CONFLICT (name) DO UPDATE SET endpoint = EXCLUDED.endpoint, hooks = EXCLUDED.hooks, \
             uses = EXCLUDED.uses, identity_claims = EXCLUDED.identity_claims, approval_tools = EXCLUDED.approval_tools, hook_config = '{}'::jsonb",
        )
        .bind(&cap.name)
        .bind(format!(
            "registry.example/kubeclaw-capability-{}@sha256:{}",
            cap.name,
            "0".repeat(64)
        ))
        .bind(&cap.endpoint)
        .bind(&cap.hooks)
        // TEST-ONLY `--capability-uses`: applied on conflict too.
        .bind(uses)
        // TEST-ONLY `--capability-identity-claims`: applied on conflict too.
        .bind(claims)
        // TEST-ONLY `--capability-approval-tools`: applied on conflict too.
        .bind(approval)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("inserting capability_manifest '{}'", cap.name))?;
    }

    // Raw resource grants (Task 8): unlike `--grant-tool`, which always
    // formats its argument as `tool:<name>`, `--grant` names the resource
    // verbatim -- e.g. `capability:echo` -- so a fixture can grant
    // anything `PolicyEngine::authorize` checks, not only registry tools.
    for resource in &args.grant {
        grant_resource(
            &mut tx,
            &args.channel_instance_id,
            user_id,
            resource,
            ceiling_role,
        )
        .await?;
    }

    tx.commit()
        .await
        .context("committing seed-e2e-fixture transaction")?;

    println!("CHANNEL_CREDENTIAL={credential}");
    Ok(())
}

/// Grants `invoke` on `resource` to both `user_id` (the principal's own
/// grant) and `channel_instance_id` (the channel's ceiling) via one fresh
/// role bound to both subjects -- `SqlPolicyEngine::authorize`
/// (crates/policy/src/sql.rs) requires the *intersection* of a principal's
/// grants and its channel's ceiling, so a resource granted to only one of
/// the two is invisible to every turn on this channel instance.
async fn grant_resource(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    channel_instance_id: &str,
    user_id: Uuid,
    resource: &str,
    ceiling_role: &str,
) -> anyhow::Result<()> {
    let role_id: Uuid = sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
        .bind(format!("e2e-fixture-{resource}-{}", Uuid::new_v4()))
        .fetch_one(&mut **tx)
        .await
        .context("inserting role")?;
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(&mut **tx)
        .await
        .context("inserting role_permission")?;
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user_id.to_string())
    .execute(&mut **tx)
    .await
    .context("inserting role_binding for the user")?;
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', $2)",
    )
    .bind(role_id)
    .bind(channel_instance_id)
    .execute(&mut **tx)
    .await
    .context("inserting role_binding for the channel ceiling")?;
    // D4 U8(a): every seed-e2e-fixture channel is verification='none'
    // (unverified, hardcoded above) -- D4's authorize()-time cap
    // intersects an unverified channel's ceiling with role
    // unverified-ceiling's own permissions. Without also widening that
    // role here, every fixture-granted resource would become invisible
    // to every e2e/integration test using this fixture the instant D4
    // ships. Idempotent (role_permission's own (role_id, verb, resource)
    // PK, ON CONFLICT DO NOTHING): this command re-runs against the same
    // long-lived database on every invocation (see this function's own
    // doc comment), and unverified-ceiling is a single GLOBAL row this
    // fixture never deletes/recreates (unlike the per-resource role
    // above), so a second grant of the same resource must be a no-op.
    let unverified_ceiling_role_id: Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
            .bind(ceiling_role)
            .fetch_one(&mut **tx)
            .await
            .with_context(|| {
                format!("looking up the {ceiling_role} role (migrations 0023/0033 must have run)")
            })?;
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2) \
         ON CONFLICT (role_id, verb, resource) DO NOTHING",
    )
    .bind(unverified_ceiling_role_id)
    .bind(resource)
    .execute(&mut **tx)
    .await
    .with_context(|| format!("widening {ceiling_role} for the e2e fixture (U8a)"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn supervise_gateway_exits_when_the_listener_stops_and_not_before() {
        let exited = std::sync::atomic::AtomicI32::new(0);
        // Positive control: a still-serving future never triggers the exit.
        let (trigger, shutdown) = Shutdown::channel();
        let pending = supervise_gateway(
            std::future::pending::<anyhow::Result<()>>(),
            shutdown.clone(),
            |c| exited.store(c, std::sync::atomic::Ordering::SeqCst),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), pending)
                .await
                .is_err()
        );
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A post-startup serve error exits non-zero.
        supervise_gateway(
            async { Err(anyhow::anyhow!("accept loop died")) },
            shutdown.clone(),
            |c| exited.store(c, std::sync::atomic::Ordering::SeqCst),
        )
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A clean return is just as fatal: the gateway is gone either way.
        exited.store(0, std::sync::atomic::Ordering::SeqCst);
        supervise_gateway(async { Ok(()) }, shutdown.clone(), |c| {
            exited.store(c, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 1);
        // ...unless shutdown was requested: then a clean drain is expected
        // and must NOT take the process down with exit(1).
        exited.store(0, std::sync::atomic::Ordering::SeqCst);
        trigger.fire();
        supervise_gateway(async { Ok(()) }, shutdown.clone(), |c| {
            exited.store(c, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn tool_background_overrides_parse_range_check_and_must_name_a_registered_tool() {
        assert_eq!(
            parse_background_override("slow:14400").unwrap(),
            ("slow".to_string(), 14_400)
        );
        assert_eq!(parse_background_override("slow:1").unwrap().1, 1);
        assert_eq!(parse_background_override("slow:604800").unwrap().1, 604_800);
        for bad in [
            "slow",
            "slow:0",
            "slow:604801",
            "slow:-1",
            "slow:x",
            ":5",
            "slow:5:6",
        ] {
            assert!(parse_background_override(bad).is_err(), "{bad}");
        }
        let got = resolve_background(
            &["slow:60".to_string()],
            &["slow", "other"],
            "--tool-background",
        )
        .unwrap();
        assert_eq!(got, vec![Some(60), None]);
        assert!(
            resolve_background(&["ghost:60".to_string()], &["slow"], "--tool-background").is_err(),
            "an unregistered name is refused"
        );
    }

    #[test]
    fn parse_uses_override_splits_name_from_json_and_validates_it() {
        let (name, uses) =
            parse_uses_override("rag:{\"llm\":true,\"capabilities\":[\"echo\"]}").unwrap();
        assert_eq!(name, "rag");
        assert_eq!(
            uses,
            serde_json::json!({"llm": true, "capabilities": ["echo"]})
        );
        assert!(parse_uses_override("rag").is_err(), "no json part");
        assert!(parse_uses_override("rag:{not json").is_err());
        assert!(parse_uses_override("rag:[1]").is_err(), "must be an object");
        assert!(
            parse_uses_override("rag:{\"llm\":\"yes\"}").is_err(),
            "must match the Uses shape"
        );
    }

    #[test]
    fn the_uses_seed_flags_accept_chat_and_the_error_text_names_it() {
        let (name, v) = parse_uses_override(r#"rag:{"chat":true}"#).unwrap();
        assert_eq!(
            (name.as_str(), &v),
            ("rag", &serde_json::json!({"chat": true}))
        );
        assert!(parse_uses_override(r#"rag:{"embeddings":true,"chat":true}"#).is_ok());
        let e = format!(
            "{:#}",
            parse_uses_override(r#"rag:{"chat":"yes"}"#).unwrap_err()
        );
        assert!(
            e.contains(r#""chat": bool"#),
            "the error shows the accepted shape: {e}"
        );
        assert!(
            parse_uses_override(r#"rag:{"chatt":true}"#).is_err(),
            "a typo'd key still fails closed"
        );
    }

    #[test]
    fn resolve_uses_applies_overrides_defaults_the_rest_and_rejects_unregistered_names() {
        let specs = vec!["b:{\"llm\":true}".to_string()];
        let got = resolve_uses(&specs, &["a", "b"], "--x").unwrap();
        assert_eq!(
            got[0],
            serde_json::json!({"llm": false, "capabilities": []})
        );
        assert_eq!(got[1], serde_json::json!({"llm": true}));
        assert!(resolve_uses(&specs, &["a"], "--x").is_err());
    }

    #[test]
    fn approval_tools_override_parses_valid_specs() {
        let ok = |s| parse_approval_tools_override(s).unwrap();
        assert_eq!(ok("echo:echo"), ("echo".into(), vec!["echo".to_string()]));
        assert_eq!(ok("echo:echo,whoami").1, vec!["echo", "whoami"]);
        assert_eq!(ok("echo:*").1, vec!["*"]);
        assert_eq!(ok("echo: a , b").1, vec!["a", "b"]);
    }

    #[test]
    fn approval_tools_override_rejects_bad_specs() {
        for bad in ["echo", "echo:", "echo:a,,b", "echo:kubeclaw/x", "echo:a.b", "echo:a,a", "echo:a b"] {
            assert!(parse_approval_tools_override(bad).is_err(), "{bad}");
        }
        let long = format!("echo:{}", "a".repeat(65));
        assert!(parse_approval_tools_override(&long).is_err());
        let many = format!("echo:{}", (0..65).map(|i| format!("t{i}")).collect::<Vec<_>>().join(","));
        assert!(parse_approval_tools_override(&many).is_err());
    }

    #[test]
    fn resolve_approval_tools_defaults_empty_and_rejects_unregistered_names() {
        let specs = vec!["b:x,y".to_string()];
        let got = resolve_approval_tools(&specs, &["a", "b"]).unwrap();
        assert_eq!(got[0], serde_json::json!([]));
        assert_eq!(got[1], serde_json::json!(["x", "y"]));
        assert!(resolve_approval_tools(&specs, &["a"]).is_err());
    }

    #[test]
    fn parse_identity_claims_override_splits_name_from_json_and_validates_the_shape() {
        let (name, v) = parse_identity_claims_override(
            r#"echo:{"username":true,"groups":{"prefixes":["auth"]}}"#,
        )
        .unwrap();
        assert_eq!(name, "echo");
        assert_eq!(
            v,
            serde_json::json!({"username": true, "groups": {"prefixes": ["auth"]}})
        );
        assert!(
            parse_identity_claims_override("echo").is_err(),
            "no json part"
        );
        assert!(parse_identity_claims_override("echo:{not json").is_err());
        assert!(
            parse_identity_claims_override("echo:[1]").is_err(),
            "must be an object"
        );
        assert!(
            parse_identity_claims_override(r#"echo:{"displayname":true}"#).is_err(),
            "unknown claim"
        );
        assert!(
            parse_identity_claims_override(r#"echo:{"groups":{}}"#).is_err(),
            "a groups filter with neither key is refused, as the admin put refuses it"
        );
        assert!(
            parse_identity_claims_override(r#"echo:{"groups":true}"#).is_ok(),
            "control"
        );
    }

    #[test]
    fn resolve_identity_claims_defaults_to_none_and_rejects_unregistered_names() {
        let specs = vec![r#"b:{"email":true}"#.to_string()];
        let got = resolve_identity_claims(&specs, &["a", "b"], "--x").unwrap();
        assert_eq!(got[0], None, "undeclared stays NULL");
        assert_eq!(got[1], Some(serde_json::json!({"email": true})));
        assert!(resolve_identity_claims(&specs, &["a"], "--x").is_err());
    }

    #[test]
    fn parse_register_tool_splits_name_first_and_credential_id_last() {
        let parsed =
            parse_register_tool("http_get:tool-http-get:e2e:echo-passthrough").expect("valid spec");
        assert_eq!(parsed.name, "http_get");
        assert_eq!(parsed.image, "tool-http-get:e2e");
        assert_eq!(parsed.credential_id, "echo-passthrough");
    }

    #[test]
    fn parse_register_tool_handles_an_image_with_no_colon_at_all() {
        let parsed =
            parse_register_tool("web:example.com/web@sha256:abc:cred").expect("valid spec");
        assert_eq!(parsed.name, "web");
        assert_eq!(parsed.image, "example.com/web@sha256:abc");
        assert_eq!(parsed.credential_id, "cred");
    }

    #[test]
    fn parse_register_tool_rejects_a_spec_with_too_few_colons() {
        assert!(parse_register_tool("only-one-part").is_err());
        assert!(parse_register_tool("name:image-no-credential").is_err());
    }

    // GATE8 debug regression: an empty credential_id (`--register-tool
    // name:image:`, the "no credential" sentinel) must store zero
    // credentials, never `vec![""]` -- `resolve_base_url_envs`
    // (jobs/k8s.rs) looks up every entry in `tool_manifest.credentials`
    // against the broker catalog and bails if any id is absent, and no
    // catalog id is ever empty. Mutation that must make this fail:
    // `vec![credential_id.to_string()]` unconditionally (the pre-fix
    // shape).
    #[test]
    fn tool_manifest_credentials_treats_an_empty_credential_id_as_zero_credentials() {
        assert_eq!(tool_manifest_credentials(""), Vec::<String>::new());
    }

    // Positive control for the above: a real credential id is still
    // carried through as the tool's one credential, unchanged.
    #[test]
    fn tool_manifest_credentials_keeps_a_real_credential_id() {
        assert_eq!(
            tool_manifest_credentials("echo-passthrough"),
            vec!["echo-passthrough".to_string()]
        );
    }

    #[test]
    fn parse_register_tool_resources_splits_name_first_and_keeps_the_json_value_verbatim() {
        let parsed = parse_register_tool_resources(r#"oom_http_get:{"limits":{"memory":"16Mi"}}"#)
            .expect("valid spec");
        assert_eq!(parsed.name, "oom_http_get");
        assert_eq!(parsed.resources_json, r#"{"limits":{"memory":"16Mi"}}"#);
    }

    #[test]
    fn parse_register_tool_resources_rejects_a_spec_with_no_colon() {
        assert!(parse_register_tool_resources("only-name").is_err());
    }

    #[test]
    fn parse_register_tool_resources_rejects_malformed_json() {
        assert!(parse_register_tool_resources("name:not-json").is_err());
    }

    /// Positive control for the test above: a real JSON value (even a
    /// trivial one) must still parse -- proves the rejection above is about
    /// the value being invalid JSON, not about this function rejecting
    /// everything.
    #[test]
    fn parse_register_tool_resources_accepts_an_empty_json_object() {
        let parsed = parse_register_tool_resources("name:{}").expect("valid spec");
        assert_eq!(parsed.resources_json, "{}");
    }

    #[test]
    fn parse_register_capability_splits_name_first_and_hooks_last_even_through_a_url() {
        let parsed =
            parse_register_capability("echo:http://capability-echo:8080/mcp:kubeclaw/on_turn_pre")
                .expect("valid spec");
        assert_eq!(parsed.name, "echo");
        assert_eq!(parsed.endpoint, "http://capability-echo:8080/mcp");
        assert_eq!(parsed.hooks, vec!["kubeclaw/on_turn_pre".to_string()]);
    }

    #[test]
    fn parse_register_capability_handles_multiple_comma_separated_hooks() {
        let parsed = parse_register_capability(
            "rag:http://rag:8080/mcp:kubeclaw/on_turn_pre,kubeclaw/on_turn_post",
        )
        .expect("valid spec");
        assert_eq!(
            parsed.hooks,
            vec![
                "kubeclaw/on_turn_pre".to_string(),
                "kubeclaw/on_turn_post".to_string()
            ]
        );
    }

    #[test]
    fn parse_register_capability_accepts_an_empty_hooks_list() {
        let parsed =
            parse_register_capability("echo:http://capability-echo:8080/mcp:").expect("valid spec");
        assert!(
            parsed.hooks.is_empty(),
            "a capability with no hooks must parse to an empty list, not [\"\"]"
        );
    }

    #[test]
    fn parse_register_capability_rejects_a_spec_with_too_few_colons() {
        assert!(parse_register_capability("only-one-part").is_err());
        assert!(parse_register_capability("name:endpoint-no-hooks-separator").is_err());
    }

    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    fn logged(stdout_is_tty: bool) -> String {
        let buf = Buf::default();
        let sub = tracing_subscriber::fmt()
            .with_ansi(super::log_ansi(stdout_is_tty))
            .with_writer(buf.clone())
            .finish();
        tracing::subscriber::with_default(sub, || tracing::info!(principal_id = "p-1", "turn"));
        let out = buf.0.lock().unwrap().clone();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn logs_carry_no_ansi_escapes_unless_stdout_is_a_terminal() {
        let piped = logged(false);
        assert!(!piped.contains('\x1b'), "ANSI in non-TTY log: {piped:?}");
        assert!(piped.contains("principal_id=\"p-1\"") || piped.contains("principal_id=p-1"), "{piped:?}");
        assert!(logged(true).contains('\x1b'));
    }

    /// `KUBECLAW_ALLOW_SEED_FIXTURE` is process-global; no other test in
    /// this binary touches it, so this is safe without a lock (unlike
    /// `config.rs`'s tests, which share eight vars across several tests).
    #[test]
    fn seed_fixture_allowed_requires_exactly_the_opt_in_value() {
        std::env::remove_var("KUBECLAW_ALLOW_SEED_FIXTURE");
        assert!(
            !seed_fixture_allowed(),
            "must default to disallowed when the var is unset"
        );

        std::env::set_var("KUBECLAW_ALLOW_SEED_FIXTURE", "true");
        assert!(
            !seed_fixture_allowed(),
            "must reject a truthy-looking value that isn't exactly \"1\""
        );

        std::env::set_var("KUBECLAW_ALLOW_SEED_FIXTURE", "1");
        assert!(
            seed_fixture_allowed(),
            "must allow the documented exact opt-in value"
        );

        std::env::remove_var("KUBECLAW_ALLOW_SEED_FIXTURE");
    }

    /// F1 follow-up: this only asserts the exact chain `run_server` uses
    /// compiles and the configured durations are sane -- tonic's `Server`
    /// builder has no getters, so there is no way to assert the values
    /// took effect without actually driving traffic through a live
    /// connection (out of scope for a deterministic unit test; per the
    /// brief, no flaky timing test). What matters most here is what's
    /// absent: `.timeout(..)` is never called, since it would apply to
    /// channels' long-lived bidi streams too (see
    /// `GRPC_HTTP2_KEEPALIVE_INTERVAL`'s doc comment).
    #[test]
    fn grpc_server_builder_configures_keepalive_with_no_whole_request_timeout() {
        let _builder = Server::builder()
            .http2_keepalive_interval(Some(GRPC_HTTP2_KEEPALIVE_INTERVAL))
            .http2_keepalive_timeout(Some(GRPC_HTTP2_KEEPALIVE_TIMEOUT))
            .tcp_keepalive(Some(GRPC_TCP_KEEPALIVE));
        assert!(GRPC_HTTP2_KEEPALIVE_INTERVAL > std::time::Duration::ZERO);
        assert!(GRPC_HTTP2_KEEPALIVE_TIMEOUT > std::time::Duration::ZERO);
        assert!(GRPC_TCP_KEEPALIVE > std::time::Duration::ZERO);
    }

    use kubeclaw_coordinator::workspace_frame::encode_frames;

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    #[test]
    fn unpack_workspace_writes_exactly_the_decoded_files_and_a_matching_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let a = (sha256_hex(b"aaa"), "image/png".to_string(), b"aaa".to_vec());
        let b = (
            sha256_hex(b"bbbbb"),
            "audio/wav".to_string(),
            b"bbbbb".to_vec(),
        );
        let encoded = encode_frames(&[
            (a.0.as_str(), a.1.as_str(), a.2.as_slice()),
            (b.0.as_str(), b.1.as_str(), b.2.as_slice()),
        ]);

        unpack_workspace(dir.path(), &mut &encoded[..]).expect("valid stream unpacks");

        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest.as_array().unwrap().len(), 2);
        assert_eq!(manifest[0]["sha256"], serde_json::json!(a.0));
        assert_eq!(manifest[0]["mime"], serde_json::json!("image/png"));
        assert_eq!(manifest[1]["sha256"], serde_json::json!(b.0));

        let written_0 = std::fs::read(dir.path().join(format!("0-{}.png", &a.0[..16]))).unwrap();
        assert_eq!(written_0, a.2);
        let written_1 = std::fs::read(dir.path().join(format!("1-{}.wav", &b.0[..16]))).unwrap();
        assert_eq!(written_1, b.2);

        // No leftover temp file from the manifest's temp+rename step.
        assert!(!dir.path().join(".manifest.json.tmp").exists());
    }

    /// Positive control: zero attachments is a valid, successful run --
    /// an absent-looking directory still gets a `manifest.json` of `[]`.
    #[test]
    fn unpack_workspace_with_zero_attachments_writes_an_empty_manifest_and_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        unpack_workspace(dir.path(), &mut &b""[..]).expect("empty stream is a valid run");
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest, serde_json::json!([]));
    }

    #[test]
    fn unpack_workspace_rejects_a_corrupted_stream_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"abc".to_vec();
        let sha = sha256_hex(&bytes);
        let mut encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        let last = encoded.len() - 1;
        encoded[last] ^= 0xFF;

        let err = unpack_workspace(dir.path(), &mut &encoded[..]).unwrap_err();
        // `{err}`/`err.to_string()` only renders the outermost `.context(..)`
        // message ("decoding attachment frame stream"); `{err:#}` renders
        // the full `anyhow` chain, which is where "sha256 mismatch" lives.
        assert!(format!("{err:#}").to_lowercase().contains("sha256"));
        // Nothing partial was left behind: decode_frames fails before
        // unpack_workspace ever calls fs::write for ANY file (the whole
        // stream decodes first).
        assert!(!dir.path().join("manifest.json").exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn unpack_workspace_writes_files_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"xyz".to_vec();
        let sha = sha256_hex(&bytes);
        let encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        unpack_workspace(dir.path(), &mut &encoded[..]).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join(format!("0-{}.png", &sha[..16])))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
        let manifest_mode = std::fs::metadata(dir.path().join("manifest.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(manifest_mode & 0o777, 0o444);
    }

    /// `create_new` means a pre-existing file at the computed path (here,
    /// simulated by a symlink pointing somewhere this test does not
    /// control) is refused rather than followed or overwritten.
    #[test]
    fn unpack_workspace_refuses_to_follow_a_pre_existing_symlink_at_the_target_path() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"xyz".to_vec();
        let sha = sha256_hex(&bytes);
        let target_name = format!("0-{}.png", &sha[..16]);
        std::os::unix::fs::symlink("/nonexistent-elsewhere", dir.path().join(&target_name))
            .unwrap();
        let encoded = encode_frames(&[(sha.as_str(), "image/png", bytes.as_slice())]);
        let err = unpack_workspace(dir.path(), &mut &encoded[..]).unwrap_err();
        assert!(!dir.path().join("manifest.json").exists());
        // The symlink itself must be untouched (still a symlink, never
        // replaced by a regular file).
        assert!(std::fs::symlink_metadata(dir.path().join(&target_name))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = err;
    }

    /// Green tests are not a wired binary (G5a's lesson): `main` must give the gateway its TokenReview client and the
    /// admin surface the coordinator's own namespace.
    #[test]
    fn main_wires_the_token_reviewer_and_the_kubeclaw_namespace() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        for needle in [
            ".with_token_reviewer(",
            ".with_capabilities(capabilities.clone())",
            "K8sTokenReviewer::new(",
            ".with_kubeclaw_namespace(",
        ] {
            assert!(main_src.contains(needle), "main lost: {needle}");
        }
    }

    /// G5a's lesson: green tests are not a wired binary. `main` must register both task tools and spawn the
    /// scheduler loop (whose tick runs `task::task_tick`, proven by
    /// `the_scheduler_tick_also_runs_the_task_tick`).
    #[test]
    fn main_registers_the_task_tools_and_spawns_the_scheduler_loop() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        for needle in [
            "Arc::new(ListTasksBuiltin::new(pool.clone()))",
            "Arc::new(CancelTaskBuiltin::new(pool.clone()))",
            "cancel_task_tool.set_activity(turn_control.activity().clone())",
            "gateway_state.set_activity(turn_control.activity().clone())",
            "Arc::new(JoinTasksBuiltin::new(pool.clone()))",
            "tokio::spawn(kubeclaw_coordinator::schedule::run_scheduler(deps))",
            "task::background::run_heartbeat(deps.background.clone(), pool.clone())",
            "background_for_shutdown.shutdown_agents(&pool)",
        ] {
            assert!(main_src.contains(needle), "main lost: {needle}");
        }
    }

    /// The activity API's member source is the roster-backed one, aged by `KUBECLAW_ROSTER_MAX_AGE_SECS`; `NoMembers` is only the default.
    #[test]
    fn main_wires_the_roster_member_source() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        for needle in [
            ".with_member_source(Arc::new(kubeclaw_coordinator::activity::roster::RosterMembers::new(",
            "config.roster_max_age",
        ] {
            assert!(main_src.contains(needle), "main lost: {needle}");
        }
    }

    /// The tool output rules are loaded before the first listener binds, handed to the turn registry, and refreshed in the background.
    #[test]
    fn main_wires_output_rules() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        let load = main_src.find("OutputRules::load(").expect("main lost: OutputRules::load(");
        for later in ["TcpListener::bind(", "serve_admin("] {
            let at = main_src.find(later).unwrap_or_else(|| panic!("main lost: {later}"));
            assert!(load < at, "OutputRules::load( must come before {later}");
        }
        assert!(main_src.contains("spawn_refresher("), "main lost: spawn_refresher(");
        // Each of the three sites that hand the handle on is pinned on its own and must precede the first listener or gateway start.
        let first_serve = ["serve_gateway(", "supervise_gateway(", "TcpListener::bind("]
            .iter()
            .filter_map(|n| main_src.find(n))
            .min()
            .expect("main lost: the gateway listener");
        for site in [
            "TurnControl::from_config(&config).with_output_rules(",
            "BackgroundJobs::new(config.background.clone()).with_output_rules(",
            "gateway_state.set_output_rules(",
        ] {
            let at = main_src.find(site).unwrap_or_else(|| panic!("main lost: {site}"));
            assert!(at < first_serve, "{site} must come before the first listener or gateway start");
        }
    }

    /// The three test-only tick knobs (KUBECLAW_HOOK_NOTICE_TICK_SECS, KUBECLAW_TASK_EVENT_TICK_SECS,
    /// KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS) reach the workers they configure: a parsed but unwired knob would leave the e2e
    /// overlay's shorter value without effect and the e2e waits derived from it too short.
    #[test]
    fn main_wires_the_tick_knobs_into_their_workers() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src: String = src[..src.find("#[cfg(test)]").expect("test module")]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let call = |start: &str, end: &str| -> String {
            let at = main_src.find(start).unwrap_or_else(|| panic!("main lost: {start}"));
            main_src[at..at + main_src[at..].find(end).expect("call end")].to_string()
        };
        assert!(call("hook_notice::spawn_hook_notice_worker(", ");").contains("config.hook_notice_tick_secs"));
        assert!(call("task::events::spawn_task_event_worker(", ");").contains("config.task_event_tick_secs"));
        assert!(!main_src.contains("events::TASK_EVENT_TICK"), "the task-event worker must not ignore the configured tick");
        let prober = call("capability::probe::run_capability_prober(", "shutdown.clone(),");
        assert!(prober.contains("interval: std::time::Duration::from_secs(config.capability_probe_interval_secs)"), "{prober}");
    }

    /// G6: TurnDeps -> launcher -> `set_agents` (a failed set aborts) -> gateway listener serves, in that source order; one launcher.
    #[test]
    fn main_builds_the_agent_launcher_after_deps_and_sets_it_before_the_gateway_serves() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        let at = |needle: &str| main_src.find(needle).unwrap_or_else(|| panic!("main lost: {needle}"));
        let deps = at("let deps = Arc::new(TurnDeps");
        let launcher = at("TurnAgentLauncher::new(deps.clone())");
        let set = at(".set_agents(weak)");
        let serve = at("serve_gateway(gateway_listener,");
        assert!(deps < launcher && launcher < set && set < serve, "order: deps, launcher, set, serve");
        assert_eq!(main_src.matches("TurnAgentLauncher::new(").count(), 1, "one launcher");
        assert_eq!(main_src.matches(".set_agents(").count(), 1, "one set");
        assert!(main_src[set..serve].contains(".context(\"wiring the agent launcher into the gateway\")?"), "a failed set aborts startup");
        assert!(main_src[launcher..set].contains("Arc::downgrade("), "the gateway gets a Weak");
        assert!(!main_src.contains("drop(agent_launcher"), "the launcher must live as long as main: dropping it makes the gateway answer unavailable");
        // The gateway state and the turn deps share ONE live-turn set: the launcher admits against `deps.live_turns`, the gateway checks tokens
        // against the state's. Both are the one `live_turns` binding (a runtime `Arc::ptr_eq` would need the whole of `main`).
        assert_eq!(main_src.matches("LiveTurns::default()").count(), 1, "one live-turn set is created");
        assert!(main_src[deps..launcher].contains("live_turns: live_turns.clone(),"), "deps get the shared set");
        assert!(main_src[launcher..set].contains("            live_turns.clone(),\n"), "the gateway state gets the same set");
    }

    /// A startup failure after loops were spawned must not make each of them log "ended outside shutdown".
    #[test]
    fn run_server_marks_the_process_ending_on_every_return() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        let start = main_src.find("async fn run_server() ->").expect("run_server");
        let end = main_src.find("async fn run_server_inner(").expect("run_server_inner");
        let body = &main_src[start..end];
        let guard = body.find("let _ending = kubeclaw_coordinator::supervise::MarkShuttingDownOnDrop;").expect("drop guard");
        let inner = body.find("run_server_inner(shutdown.clone(), serving)").expect("the server future");
        assert!(guard < inner, "the guard is held before the server future runs");
    }

    /// The opt-in metrics listener is bound inline (a failure aborts startup), only when configured, and served with the
    /// shutdown handle through the header-timeout server and the metrics router.
    #[test]
    fn main_binds_the_metrics_listener_inline_only_when_configured_and_serves_it_with_shutdown() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        let at = |needle: &str| main_src.find(needle).unwrap_or_else(|| panic!("main lost: {needle}"));
        let gw_bind = at("binding workload gateway listener");
        let m_match = at("match config.metrics_bind {");
        let m_ctx = at(".with_context(|| format!(\"binding metrics listener on {bind}\"))?");
        let m_serve = at("kubeclaw_coordinator::metrics::router()");
        let gw_serve = at("serve_gateway(gateway_listener,");
        assert!(gw_bind < m_match && m_match < m_ctx && m_ctx < m_serve, "order: bind with context, then serve");
        assert!(m_ctx < gw_serve, "bound before anything serves");
        assert!(main_src[m_match..m_ctx].contains("Some(bind)"), "bound only when configured");
        assert!(main_src[m_ctx..m_ctx + 200].contains("None => None"), "no listener when unset");
        assert_eq!(main_src.matches("metrics::router()").count(), 1);
        let call = &main_src[m_serve..m_serve + 200];
        assert!(call.contains("HEADER_READ_TIMEOUT") && call.contains("s,"), "{call}");
        assert!(main_src[m_serve - 200..m_serve].contains("net::serve_with_header_timeout("), "header-timeout server");
        assert!(main_src[m_match..m_serve + 300].contains("shutdown.clone()"), "shutdown handle");
        assert!(!main_src.contains("serve_maybe_tls(\n                listener,\n                kubeclaw_coordinator::metrics"), "plain HTTP");
    }

    /// Lesson of "workspace tests mask startup panics": the health handle must be loaded before the first listener, shared
    /// with the turn loop and the gateway, and the prober must be spawned. (Task 6 adds the admin surface to this pin.)
    #[test]
    fn main_loads_capability_health_wires_it_and_spawns_the_prober() {
        let src = include_str!("kubeclaw-coordinator.rs");
        let main_src = &src[..src.find("#[cfg(test)]").expect("test module")];
        for needle in [
            "CapabilityHealth::load(pool.clone())",
            "health: health.clone(),",
            ".with_health(health.clone())",
            "capability::probe::run_capability_prober(",
        ] {
            assert!(main_src.contains(needle), "main lost: {needle}");
        }
        assert_eq!(
            main_src.matches(".with_health(health.clone())").count(),
            2,
            "gateway AND admin"
        );
        assert!(
            main_src.find("CapabilityHealth::load").unwrap()
                < main_src.find("let deps = Arc::new(TurnDeps").unwrap(),
            "the handle is loaded before anything can serve"
        );
        // ONE instance: a second handle (another load, or a disabled/in-memory one) would split the breaker from the
        // state the prober and the admin surface report.
        assert_eq!(main_src.matches("CapabilityHealth::load(").count(), 1);
        for other in [
            "CapabilityHealth::new(",
            "CapabilityHealth::new_with_clock(",
            "CapabilityHealth::in_memory(",
            "CapabilityHealth::disabled(",
        ] {
            assert!(
                !main_src.contains(other),
                "main builds a second health handle: {other}"
            );
        }
        // The prober is given a CLONE of that handle (it shares the Arc), not anything else.
        let at = main_src
            .find("capability::probe::run_capability_prober(")
            .unwrap();
        let call = &main_src[at..at + main_src[at..].find("shutdown.clone(),").unwrap()];
        assert!(
            call.contains("health.clone(),"),
            "the prober must be handed health.clone(): {call}"
        );
    }

    /// Follow-up fix: a failure on the SECOND attachment (after the first
    /// has already been written successfully) must clean up the first
    /// attachment's file too, not just avoid writing a manifest -- a
    /// failed run leaves the directory as it started, not a partial
    /// write. Triggers the failure by pre-creating a file at the second
    /// attachment's own generated path, so its `create_new` fails exactly
    /// like a real collision would.
    #[test]
    fn unpack_workspace_cleans_up_an_already_written_file_when_a_later_attachment_fails() {
        let dir = tempfile::tempdir().unwrap();
        let a = (sha256_hex(b"aaa"), "image/png".to_string(), b"aaa".to_vec());
        let b = (
            sha256_hex(b"bbbbb"),
            "audio/wav".to_string(),
            b"bbbbb".to_vec(),
        );
        let second_path = dir.path().join(format!("1-{}.wav", &b.0[..16]));
        std::fs::write(&second_path, b"pre-existing").unwrap();

        let encoded = encode_frames(&[
            (a.0.as_str(), a.1.as_str(), a.2.as_slice()),
            (b.0.as_str(), b.1.as_str(), b.2.as_slice()),
        ]);
        let err = unpack_workspace(dir.path(), &mut &encoded[..]).unwrap_err();
        assert!(format!("{err:#}").contains("creating"));

        let first_path = dir.path().join(format!("0-{}.png", &a.0[..16]));
        assert!(
            !first_path.exists(),
            "the first attachment, already written before the second one failed, must be \
             cleaned up"
        );
        assert!(!dir.path().join("manifest.json").exists());
        assert!(!dir.path().join(".manifest.json.tmp").exists());
        // The pre-existing file at the second path is untouched -- it was
        // never in `written` (its own `create_new` is what failed), so
        // cleanup must never remove a path this call didn't itself create.
        assert_eq!(std::fs::read(&second_path).unwrap(), b"pre-existing");
    }
}

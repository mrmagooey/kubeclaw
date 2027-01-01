use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::{Catalog, CredentialId, KeyRing};
use kubeclaw_coordinator::config::JobRunnerKind;
use kubeclaw_coordinator::server::{
    bare_broker_base_url, build_wiring, load_catalog_and_keyring, open_database_with_tls, serve, Base, Opened,
    Externals, StartupParams,
};
use kubeclaw_coordinator::{
    CoordinatorConfig, JobRunner, K8sJobRunner, LlmProvider,
};
use uuid::Uuid;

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
    // The bucket client logs request URLs and retries at info and debug: kept at warn unless `RUST_LOG` names it.
    let targets = kubeclaw_coordinator::export::quiet_object_store(targets);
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
            // (verified: `KeyRing::mint` is called only from `jobs/k8s/`,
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
        if cmd == "export-check" {
            // Operator check of the export bucket from inside the coordinator pod: reads the same KUBECLAW_EXPORT_* settings, runs every
            // call the export makes and prints one line per call. No database, no export row.
            if argv.next().is_some() {
                anyhow::bail!("export-check takes no arguments");
            }
            return kubeclaw_coordinator::export::check::run_cli().await;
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

    match run_server().await {
        Err(e) => match e.downcast_ref::<kubeclaw_coordinator::replica::StartupRefused>() {
            // A refusal with its own exit code (the pooler check in active mode exits 70); every other startup error exits 1.
            Some(refused) => {
                tracing::error!("{e:#}");
                std::process::exit(refused.code);
            }
            None => Err(e),
        },
        ok => ok,
    }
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
            // unscoped: offline operator CLI
            &kubeclaw_broker::ScopeClaim::Unscoped,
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
    let params = StartupParams::from_env()?;
    // Before any database access: an active replica without its pod address would register 127.0.0.1 and be forwarded to by peers.
    kubeclaw_coordinator::replica::require_pod_ip(params.config.mode, |k| std::env::var(k).ok())?;
    let tls = params.listener_tls.as_ref().map(|t| t.acceptor.clone());
    let mut db = match open_database_with_tls(&params.config, shutdown.clone(), tls).await? {
        Opened::Ready(db) => db,
        // SIGTERM while waiting for the singleton lock: nothing was started.
        Opened::Shutdown => return Ok(()),
    };
    // From here the replica row exists: an error before `serve` stops it (row marked stopped, locks released) on its way out.
    let (stage, externals) = match load_externals(&params, &db.pool).await {
        Ok(x) => x,
        Err(e) => {
            db.stop_replica().await;
            return Err(e);
        }
    };
    let wiring = build_wiring(
        Base {
            params,
            pool: db.pool,
            readiness: db.readiness,
            singleton: db.singleton,
            replica: db.replica,
            early_health: db.early_health,
            catalog: stage.catalog,
            keyring: stage.keyring,
            egress_profiles: stage.egress_profiles,
        },
        externals,
    )
    .await?;
    serve(wiring, shutdown, serving, None).await
}

/// The catalog, keyring and the three external clients (the stages between the database and the wiring).
async fn load_externals(
    params: &StartupParams,
    pool: &sqlx::PgPool,
) -> anyhow::Result<(kubeclaw_coordinator::server::CatalogAndKeyring, Externals)> {
    let stage = load_catalog_and_keyring(&params.config, pool).await?;
    let externals = build_externals(&params.config, &stage.catalog, &stage.keyring, &stage.egress_profiles, pool).await?;
    Ok((stage, externals))
}

/// The three external clients, built here because they need the Kubernetes client and the process environment.
async fn build_externals(
    config: &CoordinatorConfig,
    catalog: &Catalog,
    keyring: &KeyRing,
    egress_profiles: &kubeclaw_coordinator::egress::EgressProfilesHandle,
    pool: &sqlx::PgPool,
) -> anyhow::Result<Externals> {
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
            .with_egress_profiles(egress_profiles.clone())
            .with_job_registry(Arc::new(kubeclaw_coordinator::jobs::k8s::PgJobRegistry(pool.clone())))
            .with_task_network_policies(kubeclaw_coordinator::jobs::k8s::TaskPolicyConfig {
                enabled: config.task_network_policies,
                deny: config.task_network_policy_deny_cidrs.clone(),
                allow: config.task_network_policy_allow_cidrs.clone(),
            });
            // Logs once whether the coordinator may exec into pods (the optional warm-sandboxes RBAC component).
            k8s_runner.probe_warm_exec().await;
            // With per-task network policies on, whether it may create NetworkPolicies (the optional task-network-policies RBAC component).
            // A denial is a warning only: scoped starts that need a policy are refused at call time.
            if config.task_network_policies {
                if let Some(warning) = kubeclaw_coordinator::config::allow_list_warning(true, &config.task_network_policy_allow_cidrs) {
                    tracing::warn!("{warning}");
                }
                for warning in kubeclaw_coordinator::config::allow_inside_deny_warnings(
                    &config.task_network_policy_allow_cidrs,
                    &config.task_network_policy_deny_cidrs,
                ) {
                    tracing::warn!("{warning}");
                }
                k8s_runner.probe_task_policies().await;
            } else {
                tracing::info!("KUBECLAW_TASK_NETWORK_POLICIES is off: the NetworkPolicy RBAC probe is skipped at startup");
            }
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

    let broker_bare_base_url = bare_broker_base_url(config);
    let llm: Arc<dyn LlmProvider> = kubeclaw_coordinator::llm::router::build_routing_provider(
        &config.llm,
        &broker_bare_base_url,
        keyring,
    )?;
    // Direct tool calls (`POST /v1/tool-calls`) are runs whose "model" is answered in process; every other model goes to the router.
    let llm = kubeclaw_coordinator::llm::direct::DirectCallProvider::wrap(llm);

    Ok(Externals {
        jobs,
        token_reviewer,
        llm,
    })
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
/// happens to be empty. `resolve_base_url_envs` (jobs/k8s/) then looks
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

/// `tool:<name>` for every `--grant-tool`. A malformed name (e.g. an already-prefixed `tool:x`) would be written verbatim into the
/// shared `unverified-ceiling` row and break every later role put on this database, so it is refused like the admin API does.
fn tool_grant_resources(names: &[String]) -> anyhow::Result<Vec<String>> {
    let grants: Vec<String> = names.iter().map(|n| format!("tool:{n}")).collect();
    if let Some(bad) = grants.iter().find(|g| !kubeclaw_store::rbac::valid_resource_string(g)) {
        anyhow::bail!("--grant-tool names a tool, not a resource: {bad:?} is not a valid resource string");
    }
    Ok(grants)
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

    let pool = kubeclaw_store::pool::options()
        .max_connections(2)
        .connect(&args.database_url)
        .await
        .context("connecting to Postgres")?;

    // High-entropy, machine-generated bearer credential -- see
    // `channel::auth::verify_channel_credential`'s doc comment for why this
    // is compared (not stored) as plaintext.
    let credential = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    // Per-tool rows, resolved here and written by the store in the same order.
    let tools = register_tools
        .iter()
        .zip(&tool_uses)
        .zip(&tool_identity_claims)
        .zip(&tool_background)
        .map(|(((tool, uses), claims), background)| {
            // Named override (--register-tool-resources) if this tool has one,
            // else the same `{}` every fixture-registered tool got before that
            // flag existed.
            let resources_json = tool_resources_overrides
                .iter()
                .find(|r| r.name == tool.name)
                .map(|r| r.resources_json.as_str())
                .unwrap_or("{}");
            // `--workspace-tool` (docs/specs/2026-09-30-v2-tool-attachments.md,
            // task-5 fix round 1, finding 3): two e2e tests sharing one Postgres
            // (`broker_and_coordinator`'s `OnceLock`) and reusing the SAME tool
            // name with different `--workspace-tool` membership must each get
            // their own value; the store's upsert binds it in both directions.
            let needs_workspace = args.workspace_tool.iter().any(|n| n == &tool.name);
            kubeclaw_store::fixture::FixtureTool {
                name: tool.name.clone(),
                image: tool.image.clone(),
                credentials: tool_manifest_credentials(&tool.credential_id),
                resources_json: resources_json.to_string(),
                needs_workspace,
                uses: uses.clone(),
                identity_claims: claims.clone(),
                background_deadline_seconds: *background,
            }
        })
        .collect();

    let mut tool_grants = tool_grant_resources(&args.grant_tool)?;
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
            tool_grants.push(format!("credential:{}", tool.credential_id));
        }
    }

    let capabilities = register_capabilities
        .iter()
        .zip(&capability_uses)
        .zip(&capability_identity_claims)
        .zip(&capability_approval_tools)
        .map(
            |(((cap, uses), claims), approval)| kubeclaw_store::fixture::FixtureCapability {
                name: cap.name.clone(),
                endpoint: cap.endpoint.clone(),
                hooks: cap.hooks.clone(),
                uses: uses.clone(),
                identity_claims: claims.clone(),
                approval_tools: approval.clone(),
            },
        )
        .collect();

    // Raw resource grants (Task 8): unlike `--grant-tool`, which always
    // formats its argument as `tool:<name>`, `--grant` names the resource
    // verbatim -- e.g. `capability:echo` -- so a fixture can grant
    // anything `PolicyEngine::authorize` checks, not only registry tools.
    let fixture = kubeclaw_store::fixture::SeedFixture {
        channel_instance_id: &args.channel_instance_id,
        channel_type: &args.channel_type,
        principal_username: &args.principal_username,
        credential: &credential,
        rewrite_verification: explicit.is_some(),
        verification: explicit.map_or("none", |v| v.as_db_str()),
        ceiling_role,
        tools,
        tool_grants,
        capabilities,
        grants: args.grant.clone(),
    };
    kubeclaw_store::fixture::seed_e2e_fixture(&pool, &fixture).await?;

    println!("CHANNEL_CREDENTIAL={credential}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    // (jobs/k8s/) looks up every entry in `tool_manifest.credentials`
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

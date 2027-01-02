//! Stages 5 to 7 of startup: everything built from the stage 1-4 results before any listener binds.

use std::sync::Arc;

use anyhow::Context;
use crate::replica::Replica;
use kubeclaw_broker::{Catalog, KeyRing};
use sqlx::PgPool;

use super::params::StartupParams;
use crate::jobs::JobRunner;
use crate::{
    AdminState, BlobState, CancelScheduleBuiltin, CancelTaskBuiltin, CapabilityClient,
    ConnectionRegistry, CoordinatorConfig, HttpMcpClient, JoinTasksBuiltin, ListAttachmentsBuiltin,
    ListSchedulesBuiltin, ListTasksBuiltin, LlmProvider, LocalAuthenticator, MatrixVerifier,
    ReadAttachmentBuiltin, ReadMessageBuiltin, RegistryOutboundSink, ScheduleTurnBuiltin, TurnDeps,
};
use crate::task::background::BackgroundJobs;

const DEFAULT_MODEL: &str = "claude-3-5-sonnet-fake";

/// TTL on the identity token minted per capability call. Short-lived by
/// design (spec §5.1): it only needs to outlive one `tools/call` round
/// trip, not a whole turn.
const CAPABILITY_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The three external clients a coordinator process needs and tests replace: the job runner, the
/// workload-token reviewer and the model provider. The binary builds the production ones
/// (`build_externals`); tests pass fakes.
pub struct Externals {
    pub jobs: Arc<dyn JobRunner>,
    pub token_reviewer: Arc<dyn crate::gateway::token_review::TokenReviewer>,
    pub llm: Arc<dyn LlmProvider>,
}

/// What stages 1-3 produced, handed to [`build_wiring`].
pub struct Base {
    pub params: StartupParams,
    pub pool: PgPool,
    pub readiness: crate::readiness::Readiness,
    /// The singleton lock `open_database` took (carried to the end of `serve`).
    pub singleton: Option<crate::singleton::SingletonLock>,
    /// This process's replica identity (instance lock, row, leader gate); `None` only with the singleton-lock test hook off.
    pub replica: Option<crate::replica::Replica>,
    /// The health-only listener `open_database` bound; `serve_blob` hands it over to the blob router.
    pub early_health: Option<super::EarlyHealth>,
    pub catalog: Catalog,
    pub keyring: KeyRing,
    pub egress_profiles: crate::egress::EgressProfilesHandle,
}

/// The startup seam of the coordinator library: everything `serve` needs, built with no listener bound.
///
/// Construct only via [`build_wiring`] (the fields are public for `serve` and tests to read, not for assembly by hand).
/// `config` is moved in: `serve` and the loops read it from here, so nothing else holds the configuration afterwards.
///
/// Ownership contract: the `Wiring` owns the only strong `Arc<TurnAgentLauncher>` (`agent_launcher`); the gateway holds a
/// `Weak`. Dropping the `Wiring` therefore makes gateway agent runs answer `agent_runs_unavailable`, and `serve` holds it
/// until it returns.
pub struct Wiring {
    pub config: CoordinatorConfig,
    pub listener_tls: Option<crate::net::ListenerTls>,
    pub pool: PgPool,
    pub readiness: crate::readiness::Readiness,
    /// Released LAST by `serve`; dropping it without that closes its connection.
    pub singleton: Option<crate::singleton::SingletonLock>,
    /// Stopped by `shutdown_sequence` (row marked stopped, instance lock released) before the singleton lock; `None` in tests that build a `Wiring` directly.
    pub replica: Option<crate::replica::Replica>,
    /// `None` in tests that build a `Wiring` directly; `serve` hands it to the blob listener.
    pub early_health: Option<super::EarlyHealth>,
    pub keyring: KeyRing,
    pub registry: Arc<ConnectionRegistry>,
    pub sink: Arc<RegistryOutboundSink>,
    pub deps: Arc<TurnDeps>,
    pub gateway_state: Arc<crate::gateway::GatewayState>,
    pub admin_state: Arc<AdminState>,
    pub blob_state: Arc<BlobState>,
    pub secret_writer: Arc<dyn crate::secrets::writer::SecretWriter>,
    pub turn_control: Arc<crate::turn::control::TurnControl>,
    pub output_rules: Arc<crate::output_rules::OutputRules>,
    pub health: crate::capability::health::CapabilityHealth,
    pub capabilities: Arc<dyn CapabilityClient>,
    pub live_turns: Arc<crate::turn::live::LiveTurns>,
    pub large_reads: Arc<tokio::sync::Semaphore>,
    /// The ONLY strong reference to the agent launcher: the gateway holds a `Weak` (G6), so the launcher lives exactly as long as
    /// this `Wiring` (which `serve` keeps until it returns). Dropping it makes gateway agent runs answer `agent_runs_unavailable`.
    pub agent_launcher: Arc<crate::turn::agent::launcher::TurnAgentLauncher>,
    /// The signal bus (HA R6): no connection until `spawn_background_loops` starts it, so a test `Wiring` runs on polls alone.
    pub signal_bus: Arc<crate::signal_bus::SignalBus>,
    /// The drain window after a stop signal (zero in single mode); read by `serve`.
    pub drain: std::time::Duration,
}

/// The broker origin without the `/anthropic` credential suffix (the one place that seam is bridged). Used by the model client
/// and by the capability, service and gateway wiring.
pub fn bare_broker_base_url(config: &CoordinatorConfig) -> String {
    // Every LLM provider wants the *bare* broker origin and appends its own
    // `/<catalog entry><path>` (`/anthropic/v1/messages` for the built-in)
    // -- but `KUBECLAW_BROKER_ANTHROPIC_BASE_URL` (the same shape every
    // catalog consumer, e.g. a tool Job's `base_url_envs`, gets: `<broker>/
    // <catalog-entry-id>`) already carries that `/anthropic` suffix. This
    // strip is the one place that seam is bridged; see
    // `CoordinatorConfig::broker_anthropic_base_url`'s doc comment.
    config
        .broker_anthropic_base_url
        .strip_suffix("/anthropic")
        .unwrap_or(&config.broker_anthropic_base_url)
        .to_string()
}

/// The connection registry, the outbound sink and the policy engine, with the registry's redelivery hook, acks flags and
/// resend worker wired (sub-phase: registry and policy).
struct RegistryParts {
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    policy: Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync>,
}

async fn build_registry_parts(pool: PgPool, active: bool) -> anyhow::Result<RegistryParts> {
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
    // Active mode (HA R9) delivers through the outbox drain instead: its attach/promote redelivery and its resend worker are started with the
    // session presence (`spawn_session_presence`), because they need it.
    if !active {
        crate::channel::outbox::wire(&registry, pool.clone());
        // #155: the resend worker (a sweep at once, then every tick) resends unacknowledged stored channel ends, expires old ones
        // and prunes finished rows.
        let _channel_outbox_worker = crate::channel::outbox::spawn_worker(
            pool.clone(),
            registry.clone(),
            crate::channel::outbox::WORKER_TICK,
        );
    }

    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());

    let policy: Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync> =
        Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone()));
    Ok(RegistryParts { registry, sink, policy })
}

/// Active mode: the sink takes the outbox path from the start, before recovery, a listener or a schedule can produce a frame (a frame sent
/// before `set_active` would take the in-memory path).
fn install_active_outbound(
    pool: &PgPool,
    registry: &Arc<ConnectionRegistry>,
    sink: &RegistryOutboundSink,
    config: &CoordinatorConfig,
    replica: Option<&Replica>,
) {
    if let (true, Some(r)) = (config.mode == crate::config::CoordinatorMode::Active, replica) {
        crate::channel::outbound_route::install_active(pool, registry, sink, r.id());
    }
}

/// The channel and admin credential verifiers (sub-phase: verifiers).
struct VerifierSet {
    oidc: Option<Arc<crate::OidcVerifier>>,
    matrix: Option<Arc<MatrixVerifier>>,
    signed_webhook: Option<Arc<crate::SignedWebhookVerifier>>,
    channel_verifiers: crate::admin::ChannelVerifiers,
    oidc_authenticator: Option<Arc<dyn crate::auth::Authenticator>>,
}

fn build_verifiers(config: &CoordinatorConfig, keyring: &KeyRing, pool: &PgPool) -> VerifierSet {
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
            Some(Arc::new(crate::OidcVerifier::new(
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
        Arc::new(crate::SignedWebhookVerifier::new(
            url.clone(),
            Some(keyring.clone()),
        ))
    });

    let channel_verifiers = crate::admin::ChannelVerifiers::from_settings(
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
        Arc::new(crate::OidcVerifier::new(
            c.issuer.clone(),
            c.audience.clone(),
            c.jwks_url.clone(),
        ))
    });
    if let Some(w) =
        crate::config::AdminOidcConfig::orphan_warning(|k| std::env::var(k).ok())
    {
        tracing::warn!("{w}");
    }
    if admin_oidc.is_none() {
        tracing::info!(
            "admin OIDC login is disabled: KUBECLAW_ADMIN_OIDC_AUDIENCE is not set \
             (channel OIDC audiences are never accepted for admin login)"
        );
    }
    let oidc_authenticator: Option<Arc<dyn crate::auth::Authenticator>> =
        admin_oidc.as_ref().map(|verifier| {
            Arc::new(crate::auth::OidcAuthenticator::new(
                verifier.clone(),
                pool.clone(),
            )) as Arc<dyn crate::auth::Authenticator>
        });
    VerifierSet { oidc, matrix, signed_webhook, channel_verifiers, oidc_authenticator }
}

/// The process-wide turn state: live turns, pending attachments, the large-read bound, the output rules, the turn control and the
/// capability health (sub-phase: turn control).
struct ControlParts {
    live_turns: Arc<crate::turn::live::LiveTurns>,
    pending_attachments: Arc<crate::turn::live::PendingAttachments>,
    large_reads: Arc<tokio::sync::Semaphore>,
    output_rules: Arc<crate::output_rules::OutputRules>,
    turn_control: Arc<crate::turn::control::TurnControl>,
    health: crate::capability::health::CapabilityHealth,
}

async fn build_control_parts(
    pool: &PgPool,
    config: &CoordinatorConfig,
    cancel_task_tool: &CancelTaskBuiltin,
    stt: Option<Arc<crate::turn::stt::Stt>>,
    replica: Option<&Replica>,
    bus: &Arc<crate::signal_bus::SignalBus>,
) -> anyhow::Result<ControlParts> {
    // Shared with the workload gateway (Task 9): one live-turn set.
    let live_turns = Arc::new(crate::turn::live::LiveTurns::default());
    // C17: shared the same way, between the turn loop (registers) and the gateway (serves).
    let pending_attachments =
        Arc::new(crate::turn::live::PendingAttachments::default());
    // F1: one large-read semaphore for the blob listener and the workload gateway, so the bound is process-wide.
    let large_reads = Arc::new(tokio::sync::Semaphore::new(
        crate::blob::MAX_LARGE_READS,
    ));
    // G5a: one registry per process for per-conversation ordering, cancellation and the turn
    // deadline; shared with the channel service (via `deps`) and the admin surface.
    // Tool output rules: the first snapshot is built BEFORE any listener opens (an unreadable table fails startup).
    let output_rules = crate::output_rules::OutputRules::load(pool, config.tool_output_scan_budget)
        .await
        .context("loading tool output rules")?;
    let turn_control = Arc::new(with_db_slots(
        crate::turn::control::TurnControl::from_config(config)
            .with_output_rules(output_rules.clone())
            .with_stt(stt)
            .with_exports(build_exports(pool, replica).await?)
            .with_approval_waits(crate::turn::approval_wait::ApprovalWaits::unstarted(pool.clone(), bus, config.signal_poll)),
        pool,
        config,
        replica,
        bus,
    ));
    crate::turn::metrics::set_control(&turn_control);
    cancel_task_tool.set_activity(turn_control.activity().clone());
    // G6c: the capability health handle. Loaded BEFORE any listener serves (SD11): an `unreachable` capability stays hidden
    // from the first turn after a restart. ONE handle is shared by the turn loop, the workload gateway, the admin surface
    // and the prober.
    let health = crate::capability::health::CapabilityHealth::load(pool.clone())
        .await
        .context("loading capability health")?;
    // HA-D7: a replica stamps its writes so two replicas' health rows are ordered by arrival, not by unrelated seq counters.
    let health = match replica {
        Some(r) => health.with_writer(r.id()),
        None => health,
    };
    Ok(ControlParts { live_turns, pending_attachments, large_reads, output_rules, turn_control, health })
}

/// The run file export service (docs/specs/2026-12-30-v2-run-file-export.md section 9): `None` unless `KUBECLAW_EXPORTS` is true. A bad
/// setting aborts startup. The first probe runs here, before any listener serves; a failure is logged, leaves the feature on and
/// `unavailable`, and the loop of `spawn_export_probe` re-probes it. With exports off and rows left behind, one warning names the count.
async fn build_exports(pool: &PgPool, replica: Option<&Replica>) -> anyhow::Result<Option<Arc<crate::export::Exports>>> {
    let Some(config) = crate::export::ExportConfig::from_lookup(&|k| std::env::var_os(k))? else {
        match kubeclaw_store::run_export::row_count(pool).await {
            Ok(n) if n > 0 => tracing::warn!(rows = n, "exports are off but export rows exist; their files stay in the bucket and are not served"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not count export rows"),
        }
        return Ok(None);
    };
    let store = Arc::new(crate::export::store::S3Store::new(&config)?);
    let exports = crate::export::Exports::new(config, store);
    exports.probe(replica.map(|r| r.id()).unwrap_or_else(uuid::Uuid::new_v4)).await;
    Ok(Some(exports))
}

/// Active mode only: queued turns wait in their database rows, so the turn control gets the slot waiter. Single mode keeps its
/// in-memory queue and no waiter.
fn with_db_slots(
    control: crate::turn::control::TurnControl,
    pool: &PgPool,
    config: &CoordinatorConfig,
    replica: Option<&Replica>,
    bus: &Arc<crate::signal_bus::SignalBus>,
) -> crate::turn::control::TurnControl {
    match replica {
        Some(r) if r.mode() == crate::config::CoordinatorMode::Active => {
            control.with_db_slots(
                crate::turn::db_slots::DbSlots::unstarted(pool.clone(), bus, config.signal_poll),
                r.id(),
            )
        }
        _ => control,
    }
}

/// The secret backend, the service boundary policy and the user service tools (sub-phase: secrets and services).
struct SecretsParts {
    secrets_cfg: Arc<crate::secrets::SecretsConfig>,
    secret_writer: Arc<dyn crate::secrets::writer::SecretWriter>,
    service_ctx: Arc<crate::secrets::resolve::ServiceContext>,
}

fn build_secrets(
    pool: &PgPool,
    policy: &Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync>,
    catalog: &Catalog,
    keyring: &KeyRing,
    broker_bare_base_url: &str,
    builtins: &mut Vec<Arc<dyn crate::turn::tools::BuiltinTool>>,
) -> anyhow::Result<SecretsParts> {
    // Secret backends: the broker's internal write endpoint is the ONLY way this process stores a secret value; the coordinator
    // never reads one. A malformed `KUBECLAW_SECRET_BACKEND` / `KUBECLAW_BROKER_INTERNAL_URL` aborts startup.
    let secrets_cfg = Arc::new(
        crate::secrets::SecretsConfig::from_lookup(|k| std::env::var_os(k))
            .context("reading the secret backend configuration")?,
    );
    let secret_writer: Arc<dyn crate::secrets::writer::SecretWriter> = Arc::new(
        crate::secrets::writer::BrokerSecretWriter::new(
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
    let service_ctx = Arc::new(crate::secrets::resolve::ServiceContext {
        catalog: Arc::new(catalog.clone()),
        policy: service_policy.clone(),
        broker_base_url: broker_bare_base_url.to_string(),
    });
    // Spec 5.4: the user service tools. Offered only in DIRECT turns; without the boundary policy (`service_policy` None) `service_add`
    // refuses in every mode, grants or not.
    let user_services_ctx = Arc::new(
        crate::secrets::user_services::UserServicesCtx::new(
            pool.clone(),
            policy.clone(),
            service_policy.clone(),
            service_ctx.catalog.clone(),
            secret_writer.clone(),
            Arc::new(
                crate::secrets::user_services::LifecycleDeleter::new(
                    crate::secrets::lifecycle::LifecycleDeps {
                        pool: pool.clone(),
                        writer: secret_writer.clone(),
                    },
                ),
            ),
            secrets_cfg.backend,
        ),
    );
    builtins.push(Arc::new(
        crate::secrets::user_services::ServicesListBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    builtins.push(Arc::new(
        crate::secrets::user_services::ServiceAddBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    builtins.push(Arc::new(
        crate::secrets::user_services::ServiceRemoveBuiltin::new(
            user_services_ctx.clone(),
        ),
    ));
    Ok(SecretsParts { secrets_cfg, secret_writer, service_ctx })
}

/// Spawns the service, hook and parked-approval notice workers, in that order.
fn spawn_notice_workers(
    pool: &PgPool,
    sink: &Arc<RegistryOutboundSink>,
    policy: &Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync>,
    config: &CoordinatorConfig,
) {
    // Spec 5.6: approve / reject notices to the service's origin conversation (deferred while the adapter is offline, dropped after 24 h).
    let _service_notice_worker = crate::secrets::notice::spawn_service_notice_worker(
        pool.clone(),
        sink.clone(),
    );
    // docs/specs/2026-10-30-v2-hook-notices.md 4.6: capability notices queued by a hook's `_meta["kubeclaw/notice"]`, delivered to the
    // conversation the hook ran for (deferred while the adapter is offline, pruned after 24 h).
    let _hook_notice_worker = crate::hook_notice::spawn_hook_notice_worker(
        pool.clone(),
        sink.clone(),
        policy.clone(),
        std::time::Duration::from_secs(config.hook_notice_tick_secs),
    );
    // docs/specs/2026-11-25-v2-parked-approval-notices.md A1: the announcements of parked background approvals (and the one follow-up once
    // resolved elsewhere), delivered to the run's conversation while the adapter has a live session.
    // KUBECLAW_PARKED_APPROVAL_NOTICES=false: no worker at all, so already-queued notices are not delivered either (they wait, and are
    // dropped with their request or by the next enabled worker's prune).
    let _parked_notice_worker = config.parked_approval_notices.then(|| {
        crate::parked_notice::spawn_parked_notice_worker(
            pool.clone(),
            sink.clone(),
            crate::parked_notice::TICK,
        )
    });
}

/// The usage settings (prices, default model) with the unpriced-model warning logged once at startup.
async fn build_usage(config: &CoordinatorConfig, model: &str, pool: &PgPool) -> Arc<crate::usage::UsageSettings> {
    let usage = Arc::new(
        crate::usage::UsageSettings::new(
            config.model_prices.clone(),
            model,
            &config.gateway.clone().with_default_model(model),
        )
        .with_models(config.llm.models()),
    );
    usage.warn_unpriced_at_startup(pool).await;
    usage
}

/// What the voice configuration contributes to the wiring: the speech-to-text handle and the upstream entry ids to add to the
/// credential-bypass warning list (docs/specs/2026-12-03-v2-voice.md section 5).
struct AudioParts {
    stt: Option<Arc<crate::turn::stt::Stt>>,
    credential_ids: Vec<String>,
}

impl AudioParts {
    /// `base` followed by the audio entries it does not already hold.
    fn extend(&self, mut base: Vec<String>) -> Vec<String> {
        for id in &self.credential_ids {
            if !base.contains(id) {
                base.push(id.clone());
            }
        }
        base
    }
}

/// Reads `KUBECLAW_STT_*` / `KUBECLAW_TTS_*` and wires what is set; with none set it adds nothing.
fn build_audio(
    keyring: &KeyRing,
    bare: &str,
    catalog: &Catalog,
    outbound: Arc<dyn crate::turn::OutboundSink>,
    builtins: &mut Vec<Arc<dyn crate::turn::tools::BuiltinTool>>,
) -> anyhow::Result<AudioParts> {
    let config = crate::audio_config::AudioConfig::from_env()?;
    assemble_audio(&config, keyring, bare, catalog, outbound, builtins)
}

fn assemble_audio(
    config: &crate::audio_config::AudioConfig,
    keyring: &KeyRing,
    bare: &str,
    catalog: &Catalog,
    outbound: Arc<dyn crate::turn::OutboundSink>,
    builtins: &mut Vec<Arc<dyn crate::turn::tools::BuiltinTool>>,
) -> anyhow::Result<AudioParts> {
    config
        .check_catalog(catalog)
        .context("checking the voice upstreams against the broker catalog")?;
    let stt_timeout = std::time::Duration::from_secs(
        config.stt.as_ref().map_or(crate::audio_config::DEFAULT_STT_TIMEOUT_SECS, |s| s.timeout_secs),
    );
    let client = Arc::new(crate::llm::audio::AudioClient::with_stt_timeout(
        bare.to_string(),
        keyring.clone(),
        stt_timeout,
    ));
    let stt = config.stt.as_ref().map(|spec| {
        tracing::info!(entry = %spec.entry, model = %spec.model, "speech-to-text fallback enabled");
        Arc::new(crate::turn::stt::Stt::new(client.clone(), spec))
    });
    if let Some(spec) = &config.tts {
        tracing::info!(entry = %spec.entry, model = %spec.model, voice = %spec.voice, "kubeclaw/speak enabled");
        builtins.push(Arc::new(crate::turn::speak::SpeakBuiltin::new(client, spec, outbound)));
    }
    Ok(AudioParts { stt, credential_ids: config.credential_ids() })
}

/// Wires the agent launcher into the gateway (`POST /v1/agent-runs`) and, as the same object over the same `TurnDeps`, the nested-call
/// approver (C7). Both are `Weak`: the `Wiring` owns the only strong `Arc`.
fn wire_launcher(gateway_state: &crate::gateway::GatewayState, launcher: &Arc<crate::turn::agent::launcher::TurnAgentLauncher>) -> anyhow::Result<()> {
    let agents: std::sync::Weak<dyn crate::turn::agent::launcher::AgentLauncher> =
        Arc::downgrade(&(launcher.clone() as Arc<dyn crate::turn::agent::launcher::AgentLauncher>));
    gateway_state.set_agents(agents).context("wiring the agent launcher into the gateway")?;
    let approver: std::sync::Weak<dyn crate::gateway::GatewayApprover> = Arc::downgrade(&(launcher.clone() as Arc<dyn crate::gateway::GatewayApprover>));
    gateway_state.set_approver(approver).context("wiring the nested-call approver into the gateway")
}

/// Hands the gateway what it needs from the rest of the wiring: the launcher and approver, the activity hub and the output rules.
fn wire_gateway(
    gateway_state: &crate::gateway::GatewayState,
    launcher: &Arc<crate::turn::agent::launcher::TurnAgentLauncher>,
    turn_control: &Arc<crate::turn::control::TurnControl>,
    output_rules: &Arc<crate::output_rules::OutputRules>,
) -> anyhow::Result<()> {
    wire_launcher(gateway_state, launcher)?;
    gateway_state.set_activity(turn_control.activity().clone());
    gateway_state.set_turn_control(turn_control.clone());
    gateway_state.set_output_rules(output_rules.clone());
    Ok(())
}

/// Active mode only (HA R10): the gateway forwards a call for a turn another replica owns, and the admin surface fetches the live
/// arguments of an approval another replica holds (`LivePeer`, over the same forwarder). Single mode builds nothing, so the gateway's
/// forward step never runs. The peer connect timeout is read here (a bad value fails startup, in single mode too: `config::parse_peer_connect`).
fn wire_forwarder(
    gateway_state: &crate::gateway::GatewayState,
    pool: &sqlx::PgPool,
    keyring: &kubeclaw_broker::KeyRing,
    replica: Option<&Replica>,
) -> anyhow::Result<Option<(Arc<crate::forward::Forwarder>, Arc<crate::admin::live_peer::LivePeer>)>> {
    let raw = std::env::var_os(crate::forward::PEER_CONNECT_VAR);
    let connect = crate::config::parse_peer_connect(raw.as_deref())?;
    if let Some(r) = replica.filter(|r| r.mode() == crate::config::CoordinatorMode::Active) {
        let source = Arc::new(crate::forward::PgOwners(pool.clone()));
        let forwarder = crate::forward::Forwarder::new(source, r.id(), connect);
        gateway_state.set_forwarder(forwarder.clone());
        let live_peer = crate::admin::live_peer::LivePeer::new(forwarder.clone(), pool.clone(), keyring.clone());
        return Ok(Some((forwarder, live_peer)));
    }
    Ok(None)
}

/// The background-job registry; its instance id is the replica row's id when there is a replica (so the turn and agent-run owner id
/// equals the row id), a fresh one otherwise.
fn background_jobs(
    config: &CoordinatorConfig,
    output_rules: &Arc<crate::output_rules::OutputRules>,
    replica: Option<&crate::replica::Replica>,
) -> Arc<BackgroundJobs> {
    // One probe per process (lazily connected), shared with turn recovery through `Singletons`.
    let probe: Arc<dyn crate::turn::dead_owner::LockProbe> = Arc::new(crate::turn::dead_owner::PgLockProbe::new(&config.database_url));
    let gate = replica.map(|r| r.gate()).unwrap_or_else(crate::leader::LeaderGate::always);
    let jobs = BackgroundJobs::new(config.background.clone())
        .with_output_rules(output_rules.clone())
        .with_singletons(crate::singletons::Singletons::new(gate, config.mode, probe));
    Arc::new(match replica {
        Some(r) => jobs.with_instance_id(r.id()),
        None => jobs,
    })
}

/// The state of the attachment blob upload server (spec A3), the listener `CoordinatorConfig::blob_bind` declares.
fn build_blob_state(
    pool: &PgPool,
    config: &CoordinatorConfig,
    large_reads: &Arc<tokio::sync::Semaphore>,
    keyring: &KeyRing,
    catalog: &Catalog,
    large_attachment_max_bytes: usize,
) -> Arc<BlobState> {
    Arc::new(
        BlobState::new(pool.clone())
            .with_large_attachment_max_bytes(large_attachment_max_bytes)
            .with_large_reads(large_reads.clone())
            .with_channel_token_minting(keyring.clone(), Arc::new(catalog.clone()), config.channel_token_max_ttl_secs),
    )
}

/// Stages 5-7: builds every component from the stage 1-4 results and spawns the workers that start before any
/// listener binds. Binds nothing.
///
/// The replica and the early health listener travel through unchanged; when any step fails, the replica is stopped (its row marked
/// stopped, its locks released) before the error returns.
pub async fn build_wiring(mut base: Base, externals: Externals) -> anyhow::Result<Wiring> {
    let (replica, early_health) = (base.replica.take(), base.early_health.take());
    let pool = base.pool.clone();
    match build_components(base, externals, replica.as_ref()).await {
        Ok(mut wiring) => {
            wiring.replica = replica;
            wiring.early_health = early_health;
            Ok(wiring)
        }
        Err(e) => {
            if let Some(r) = replica {
                r.stop(&pool).await;
            }
            Err(e)
        }
    }
}

/// The external agent-run API's system channel (see the comment at the call site): ensured when `KUBECLAW_AGENT_RUN_API` is on.
async fn ensure_agent_run_api_channel(config: &CoordinatorConfig, pool: &PgPool) -> anyhow::Result<()> {
    if config.agent_run_api {
        let ensured = kubeclaw_store::registry::ensure_api_channel(pool)
            .await
            .context("ensuring the agent runs API channel (KUBECLAW_AGENT_RUN_API=true)")?;
        tracing::info!(
            manifest_created = ensured.manifest_created,
            instance_created = ensured.instance_created,
            "agent runs API enabled; system channel ensured"
        );
    }
    Ok(())
}

/// The task and identity builtins every coordinator offers; the cancel-task tool is returned by name because its activity hub is set
/// once the turn control exists.
fn base_builtins(
    pool: &PgPool,
    policy: &Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync>,
    context_window_tokens: u32,
) -> (Vec<Arc<dyn crate::turn::tools::BuiltinTool>>, Arc<CancelTaskBuiltin>) {
    let cancel_task_tool = Arc::new(CancelTaskBuiltin::new(pool.clone()));
    let builtins: Vec<Arc<dyn crate::turn::tools::BuiltinTool>> = vec![
        Arc::new(ScheduleTurnBuiltin::new(pool.clone())),
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        Arc::new(CancelScheduleBuiltin::new(pool.clone())),
        Arc::new(ListTasksBuiltin::new(pool.clone())),
        cancel_task_tool.clone(),
        Arc::new(JoinTasksBuiltin::new(pool.clone())),
        Arc::new(ReadMessageBuiltin::new(pool.clone(), policy.clone(), context_window_tokens)),
        Arc::new(ReadAttachmentBuiltin::new(pool.clone())),
        Arc::new(ListAttachmentsBuiltin::new(pool.clone())),
        Arc::new(crate::identity_link::LinkDeviceBuiltin::new(pool.clone(), policy.clone())),
    ];
    (builtins, cancel_task_tool)
}

/// The workload gateway's state (spec §4.4) over what `deps` already holds. `try_new` fails closed without a keyring or broker URL; the
/// live-turn set is the SAME Arc the turn loop registers into.
fn build_gateway_state(
    deps: &Arc<TurnDeps>,
    config: &CoordinatorConfig,
    broker_bare_base_url: &str,
    catalog: &Catalog,
    large_reads: &Arc<tokio::sync::Semaphore>,
    token_reviewer: Arc<dyn crate::gateway::token_review::TokenReviewer>,
) -> anyhow::Result<Arc<crate::gateway::GatewayState>> {
    // Each gateway route has its own model allow-list; say which is in force.
    for line in config.gateway.model_lines(&deps.model) {
        tracing::info!("{line}");
    }
    Ok(Arc::new(
        crate::gateway::GatewayState::try_new(
            deps.pool.clone(),
            deps.policy.clone(),
            deps.keyring.clone(),
            deps.live_turns.clone(),
            config.gateway.clone().with_default_model(&deps.model),
            broker_bare_base_url,
        )?
        .with_messages_route(config.llm.gateway_messages_route())
        .with_capabilities(deps.capabilities.clone())
        .with_capability_tool_timeout_max(std::time::Duration::from_secs(config.capability_tool_timeout_max_seconds))
        .with_health(deps.health.clone())
        .with_catalog(Arc::new(catalog.clone()))
        .with_services(deps.services.clone())
        .with_usage(deps.usage.clone())
        .with_exports(deps.turn_control.exports().cloned())
        .with_pending_attachments(deps.pending_attachments.clone())
        .with_large_reads(large_reads.clone())
        .with_task_output_max_bytes(config.background.task_output_max_bytes)
        .with_token_reviewer(token_reviewer)
        .with_cancel_broadcast(deps.background.singletons().is_active()),
    ))
}

/// The body of [`build_wiring`]; `Wiring::replica` and `early_health` are `None` in its result.
async fn build_components(base: Base, externals: Externals, replica: Option<&Replica>) -> anyhow::Result<Wiring> {
    let Base {
        params,
        pool,
        readiness,
        singleton,
        replica: _,
        early_health: _,
        catalog,
        keyring,
        egress_profiles,
    } = base;
    let StartupParams {
        config,
        listener_tls,
        capability_roots,
        context_window_tokens,
        max_output_tokens,
        thinking_budget,
        large_attachment_max_bytes,
        default_system_prompt,
        drain,
    } = params;
    let Externals {
        jobs,
        token_reviewer,
        llm,
    } = externals;
    let broker_bare_base_url = bare_broker_base_url(&config);

    // The external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md section 6): the system channel type and the `kubeclaw-api`
    // instance that anchor every API run are created if absent, after the migrations (the pool is migrated) and before any listener or
    // worker starts. Never an overwrite; an error (for example another type under the instance's id) aborts startup, failing closed.
    ensure_agent_run_api_channel(&config, &pool).await?;

    let RegistryParts { registry, sink, policy } = build_registry_parts(pool.clone(), config.mode == crate::config::CoordinatorMode::Active).await?;
    install_active_outbound(&pool, &registry, &sink, &config, replica);

    // Created before the turn control: the database slot waiter subscribes to it.
    let signal_bus = crate::signal_bus::SignalBus::new();
    let (mut builtins, cancel_task_tool) = base_builtins(&pool, &policy, context_window_tokens);

    let capabilities: Arc<dyn CapabilityClient> = Arc::new(
        HttpMcpClient::with_extra_roots(
            crate::capability::CAPABILITY_CALL_TIMEOUT,
            capability_roots,
        )
        // The broker base the gateway's `UpstreamClient` uses; an upstream capability is reached through it.
        .with_broker(broker_bare_base_url.clone(), keyring.clone())
        // A background run's call reports its progress to the run's task; the gateway's client has no sink.
        .with_progress_sink(Arc::new(crate::capability::progress::DbProgressSink { pool: pool.clone() })),
    );

    let VerifierSet { oidc, matrix, signed_webhook, channel_verifiers, oidc_authenticator } =
        build_verifiers(&config, &keyring, &pool);
    let audio = build_audio(&keyring, &broker_bare_base_url, &catalog, sink.clone(), &mut builtins)?;
    let ControlParts { live_turns, pending_attachments, large_reads, output_rules, turn_control, health } =
        build_control_parts(&pool, &config, &cancel_task_tool, audio.stt.clone(), replica, &signal_bus).await?;
    let SecretsParts { secrets_cfg, secret_writer, service_ctx } =
        build_secrets(&pool, &policy, &catalog, &keyring, &broker_bare_base_url, &mut builtins)?;
    spawn_notice_workers(&pool, &sink, &policy, &config);
    let coordinator_model = std::env::var("KUBECLAW_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
    let jobs_for_admin = jobs.clone();
    let usage = build_usage(&config, &coordinator_model, &pool).await;
    let deps = Arc::new(TurnDeps {
        services: service_ctx.clone(),
        usage: usage.clone(),
        egress_tag_grace: config.egress_tag_grace,
        background: background_jobs(&config, &output_rules, replica),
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
        reserved_oidc_issuers: crate::oidc_issuer::reserved_issuers(
            config.oidc_issuer.as_deref(),
            config.admin_oidc.as_ref().map(|c| c.issuer.as_str()),
        ),
        matrix,
        signed_webhook,
        health: health.clone(),
    });
    crate::channel::warn_refused_overrides(&deps).await;

    // G6: the agent launcher holds `Arc<TurnDeps>` and lives for the whole process (it is returned in `Wiring::agent_launcher`, which `serve` keeps until it returns);
    // the gateway keeps only a `Weak`. Set BEFORE the listener serves, and a failed set aborts startup.
    let agent_launcher: Arc<crate::turn::agent::launcher::TurnAgentLauncher> =
        Arc::new(crate::turn::agent::launcher::TurnAgentLauncher::new(deps.clone()));

    // Spec §4.4: the workload gateway. `try_new` fails closed without a keyring
    // or broker URL; the live-turn set is the SAME Arc the turn loop registers into.
    let gateway_state = build_gateway_state(&deps, &config, &broker_bare_base_url, &catalog, &large_reads, token_reviewer)?;
    wire_gateway(&gateway_state, &agent_launcher, &turn_control, &output_rules)?;
    let forwarder = wire_forwarder(&gateway_state, &pool, &keyring, replica)?;
    // (W2, review follow-up) The admin state is built here and `serve` builds the service from the registry,
    // the admin surface needs the SAME registry the gRPC service uses, so
    // a credential rotation/instance delete can revoke a live session.
    let admin_state = Arc::new(
        AdminState::new(
            Arc::new(crate::auth::CompositeAuthenticator::new(
                Arc::new(LocalAuthenticator::new(pool.clone())),
                oidc_authenticator,
            )),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(catalog.clone()),
            registry.clone(),
            keyring.clone(),
            turn_control.clone(),
            channel_verifiers,
            crate::admin::AgentLimits {
                coordinator_model: coordinator_model.clone(),
                allowed_models: config.profile_allowed_models(),
                max_output_tokens,
                thinking_budget_tokens: thinking_budget,
                max_iterations: config.agent_max_iterations,
            },
        )
        .with_signal_bus(signal_bus.clone(), config.signal_poll)
        .with_agent_run_api_enabled(config.agent_run_api)
        .with_agent_run_api(Arc::downgrade(&(agent_launcher.clone() as Arc<dyn crate::turn::agent::api::ApiRunStarter>)))
        .with_background_max_seconds(config.background.max_deadline_seconds)
        .with_tool_scratch_max_mib(config.background.scratch_max_mib)
        .with_capability_tool_timeout_max_seconds(config.capability_tool_timeout_max_seconds)
        .with_sandbox_warm_max_seconds(config.sandbox_warm_max_seconds)
        .with_sandbox_warm_task_max_seconds(config.sandbox_warm_task_max_seconds)
        .with_volume_max_mib(config.volume_max_mib)
        .with_conversation_retention_days(config.retention_conversation_days)
        .with_member_source(Arc::new(crate::activity::roster::RosterMembers::new(
            pool.clone(),
            config.roster_max_age,
        )))
        .with_jobs(jobs_for_admin.clone())
        .with_tool_shm_max_mib(config.background.shm_max_mib)
        .with_egress_profiles(egress_profiles.clone())
        .with_llm_credential_ids(audio.extend(config.llm_credential_ids()))
        .with_channel_token_max_ttl_secs(config.channel_token_max_ttl_secs)
        .with_access_grant_max_ttl_secs(config.access_grant_max_ttl_secs)
        .with_kubeclaw_namespace(config.admin_namespace())
        .with_health(health.clone())
        .with_secrets(secret_writer.clone(), secrets_cfg.clone())
        .with_admin_oidc_audience(config.admin_oidc.as_ref().map(|c| c.audience.clone()))
        .with_reserved_oidc_issuers(crate::oidc_issuer::reserved_issuers(
            config.oidc_issuer.as_deref(),
            config.admin_oidc.as_ref().map(|c| c.issuer.as_str()),
        ))
        .with_usage(usage.clone())
        .with_exports(turn_control.exports().cloned())
        .with_peers(forwarder),
    );

    // The attachment blob upload server's state (spec A3).
    let blob_state = build_blob_state(&pool, &config, &large_reads, &keyring, &catalog, large_attachment_max_bytes);

    Ok(Wiring {
        config,
        listener_tls,
        pool,
        readiness,
        singleton,
        replica: None,
        early_health: None,
        keyring,
        registry,
        sink,
        deps,
        gateway_state,
        admin_state,
        blob_state,
        secret_writer,
        turn_control,
        output_rules,
        health,
        capabilities,
        live_turns,
        large_reads,
        agent_launcher,
        signal_bus,
        drain,
    })
}

#[cfg(test)]
mod audio_wiring_tests {
    use super::*;
    use crate::audio_config::AudioConfig;
    use crate::turn::tools::BuiltinTool;

    fn catalog() -> Catalog {
        Catalog::from_json(&serde_json::json!({"entries": [
            {"id": "speech", "host": "h.example", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}},
            {"id": "voice", "host": "h.example", "port": 8081, "scheme": "http", "position": "header", "base_url_envs": {}},
        ]}))
        .unwrap()
    }

    fn config(vars: &[(&str, &str)]) -> AudioConfig {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        AudioConfig::from_lookup(&|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.into())).unwrap()
    }

    fn assemble(cfg: &AudioConfig, builtins: &mut Vec<Arc<dyn BuiltinTool>>) -> anyhow::Result<AudioParts> {
        let sink: Arc<dyn crate::turn::OutboundSink> = Arc::new(RegistryOutboundSink::new(Arc::new(ConnectionRegistry::new())));
        assemble_audio(cfg, &KeyRing::generate("k1"), "http://broker.invalid", &catalog(), sink, builtins)
    }

    #[test]
    fn nothing_set_registers_nothing() {
        let mut builtins = Vec::new();
        let parts = assemble(&config(&[]), &mut builtins).unwrap();
        assert!(parts.stt.is_none() && builtins.is_empty() && parts.credential_ids.is_empty());
        assert_eq!(parts.extend(vec!["chat".into()]), vec!["chat".to_string()]);
    }

    #[test]
    fn tts_only_registers_the_speak_tool_and_no_stt_handle() {
        let mut builtins = Vec::new();
        let parts = assemble(&config(&[("KUBECLAW_TTS_UPSTREAM", "voice")]), &mut builtins).unwrap();
        assert!(parts.stt.is_none());
        assert_eq!(builtins.iter().map(|b| b.name()).collect::<Vec<_>>(), vec!["kubeclaw/speak"]);
        assert_eq!(parts.credential_ids, vec!["voice".to_string()]);
    }

    #[test]
    fn both_set_return_the_stt_handle_and_two_deduplicated_credential_ids() {
        let mut builtins = Vec::new();
        let cfg = config(&[("KUBECLAW_STT_UPSTREAM", "speech"), ("KUBECLAW_TTS_UPSTREAM", "voice")]);
        let parts = assemble(&cfg, &mut builtins).unwrap();
        assert!(parts.stt.is_some() && builtins.len() == 1);
        assert_eq!(parts.credential_ids, vec!["speech".to_string(), "voice".to_string()]);
        assert_eq!(
            parts.extend(vec!["voice".into(), "chat".into()]),
            vec!["voice".to_string(), "chat".to_string(), "speech".to_string()]
        );
    }

    #[test]
    fn an_undefined_entry_is_an_error_naming_the_variable() {
        let mut builtins = Vec::new();
        let err = assemble(&config(&[("KUBECLAW_STT_UPSTREAM", "nope")]), &mut builtins).err().unwrap();
        let text = format!("{err:#}");
        assert!(text.contains("KUBECLAW_STT_UPSTREAM"), "{text}");
        assert!(builtins.is_empty());
    }
}

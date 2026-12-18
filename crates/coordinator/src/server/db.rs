//! Stage 2 of startup: the locks, the early health listener, the database pool, migrations, the replica row and the readiness checker.
//!
//! Order (HA-D4, HA-D26), in both modes: the lock stage (single: the blocking singleton lock first, then the instance session; active:
//! the instance and leader sessions, no singleton lock), the pooler self-check, the instance lock; the health-only listener; the pool,
//! the newer-schema refusal and the release gate (HA-D6: it waits not ready, before any migration), migrations, the replica row, the
//! readiness checker and the samplers. A second pod waiting on the singleton lock binds nothing.

use anyhow::Context;
use kubeclaw_broker::shutdown::Shutdown;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use std::str::FromStr;
use uuid::Uuid;

use super::{release_gate, EarlyHealth};
use crate::config::CoordinatorMode;
use crate::readiness::Readiness;
use crate::replica::{
    open_instance_session, InstanceLockHeld, InstanceSession, Replica, StartupRefused,
};
use crate::singleton::{self, Acquired, SingletonLock};
use crate::CoordinatorConfig;

/// The `application_name` of the pool's connections (HA R11 decision 15).
const POOL_APPLICATION_NAME: &str = "kubeclaw-coordinator";

/// What stage 2 produced.
pub struct Database {
    pub pool: PgPool,
    /// The readiness state the blob listener's `/readyz` reads.
    pub readiness: Readiness,
    /// The singleton lock, held until the end of `serve` (`None` in active mode, and with `CoordinatorConfig::singleton_lock` off, a test hook).
    pub singleton: Option<SingletonLock>,
    /// The replica identity (`None` only with the singleton-lock test hook off).
    pub replica: Option<Replica>,
    /// The health-only listener on the blob port (`None` when its bind failed: `serve_blob` then binds as before).
    pub early_health: Option<EarlyHealth>,
}

/// What stage 2 ended in.
pub enum Opened {
    Ready(Box<Database>),
    /// The shutdown signal arrived while waiting for the singleton lock (or, in active mode, for Postgres to accept connections): nothing
    /// was started, the caller exits 0.
    Shutdown,
}

/// The locks of the lock stage: the singleton lock (single mode) and the instance lock token.
struct Locks {
    singleton: Option<SingletonLock>,
    instance: Option<InstanceLockHeld>,
}

/// The host of `url` for the pooler refusal text.
fn url_host(url: &str) -> String {
    use sqlx::postgres::PgConnectOptions;
    url.parse::<PgConnectOptions>()
        .map(|o| o.get_host().to_string())
        .unwrap_or_else(|_| "the database".to_string())
}

/// HA-D4 steps 1 to 3. `None`: the shutdown signal arrived while waiting for the singleton lock (active mode: for Postgres). In single
/// mode the blocking singleton lock comes first (a newer pod never migrates or sweeps under a live coordinator, docs/specs/2026-12-02-v2-runtime-safety.md S13); in
/// active mode there is none. The pooler self-check refuses in active mode (exit 70) and only warns in single mode.
async fn lock_stage(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
) -> anyhow::Result<Option<Locks>> {
    if !config.singleton_lock {
        return Ok(Some(Locks {
            singleton: None,
            instance: None,
        }));
    }
    let mut singleton = None;
    if config.mode == CoordinatorMode::Single {
        match singleton::acquire(&config.database_url, shutdown.clone(), None).await? {
            Acquired::Held(l) => singleton = Some(l),
            Acquired::Shutdown => return Ok(None),
        }
    }
    let session = match config.mode {
        CoordinatorMode::Single => {
            open_instance_session(&config.database_url, Uuid::new_v4()).await?
        }
        CoordinatorMode::Active => {
            match open_active_sessions(&config.database_url, shutdown).await? {
                Some(s) => s,
                None => return Ok(None),
            }
        }
    };
    let pooler = match session.pooler_ok().await {
        Ok(ok) => ok,
        // Single mode only warns on a failed check, so an erroring check (statement timeout, connection error) warns too.
        Err(e) if config.mode == CoordinatorMode::Single => {
            tracing::warn!(error = %format!("{e:#}"), "the pooler self-check could not run; continuing in single mode");
            true
        }
        // Active mode refuses like a failed check: exit 70.
        Err(e) => return Err(e.context(StartupRefused { code: 70 })),
    };
    if !pooler {
        let refusal = singleton::pooler_refusal(&url_host(&config.database_url));
        match config.mode {
            CoordinatorMode::Active => {
                return Err(anyhow::Error::from(StartupRefused { code: 70 }).context(refusal))
            }
            CoordinatorMode::Single => tracing::warn!("{refusal}"),
        }
    }
    let instance = Some(session.take().await?);
    Ok(Some(Locks {
        singleton,
        instance,
    }))
}

/// Active mode's HA-D4 step 1: the instance and leader sessions. Active mode has no singleton-lock wait, so a connect that may clear by
/// itself (Postgres still starting up or recovering, `57P03`; shutting down; too many connections) is waited for here the way
/// [`singleton::acquire`] waits in single mode: retried every [`singleton::POLL_EVERY`], with a WARN line every [`singleton::WARN_EVERY`].
/// Any other error stays fatal. `None`: the shutdown signal arrived while waiting (the caller exits 0).
async fn open_active_sessions(
    url: &str,
    shutdown: Shutdown,
) -> anyhow::Result<Option<InstanceSession>> {
    let started = tokio::time::Instant::now();
    let mut last_warn: Option<tokio::time::Instant> = None;
    loop {
        let attempt = tokio::select! {
            biased;
            _ = shutdown.clone().wait() => return Ok(None),
            r = async { open_instance_session(url, Uuid::new_v4()).await?.open_leader(url).await } => r,
        };
        match attempt {
            Ok(session) => return Ok(Some(session)),
            Err(e) if singleton::is_connect_retry(&e) => {
                if last_warn.is_none_or(|t| t.elapsed() >= singleton::WARN_EVERY) {
                    tracing::warn!(error = %format!("{e:#}"), waited = ?started.elapsed(), "active mode: cannot connect to the database yet; retrying");
                    last_warn = Some(tokio::time::Instant::now());
                }
            }
            Err(e) => return Err(e),
        }
        tokio::select! {
            _ = shutdown.clone().wait() => return Ok(None),
            _ = tokio::time::sleep(singleton::POLL_EVERY) => {}
        }
    }
}

/// The listener TLS acceptor `open_database` loads itself when its caller has none (a failed load is logged and means no early listener:
/// the real listener will fail on the same files).
fn load_tls(config: &CoordinatorConfig) -> Result<Option<tokio_rustls::TlsAcceptor>, ()> {
    match &config.listener_tls {
        None => Ok(None),
        Some(f) => match crate::net::ListenerTls::load(&f.cert_file, &f.key_file) {
            Ok(t) => Ok(Some(t.acceptor)),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "listener TLS did not load for the early health listener; binding none");
                Err(())
            }
        },
    }
}

/// Runs the gates. A single-mode replica that finds active replicas alive gives up the singleton lock (its key is the active leader
/// lock's, so holding it would stop every leader-only loop of the fleet), waits for them to stop, takes the lock again and re-checks.
/// `None`: the shutdown signal arrived.
async fn gate_stage(
    pool: &sqlx::PgPool,
    config: &CoordinatorConfig,
    mut locks: Locks,
    readiness: &Readiness,
    shutdown: Shutdown,
) -> anyhow::Result<Option<Locks>> {
    loop {
        match release_gate::wait(pool, config, readiness, shutdown.clone()).await? {
            release_gate::Waited::Proceed => return Ok(Some(locks)),
            release_gate::Waited::Shutdown => return Ok(None),
            release_gate::Waited::ActiveRunning => {}
        }
        if let Some(held) = locks.singleton.take() {
            held.release().await;
        }
        if !release_gate::wait_for_active_stop(pool, readiness, shutdown.clone()).await {
            return Ok(None);
        }
        if config.singleton_lock {
            match singleton::acquire(&config.database_url, shutdown.clone(), None).await? {
                Acquired::Held(l) => locks.singleton = Some(l),
                Acquired::Shutdown => return Ok(None),
            }
        }
    }
}

/// HA-D4 step 5 and what follows: the pool, migrations, the replica row (after the migrations, so `schema_version` is the post-migration
/// value), phase `starting`, the readiness checker and the samplers.
async fn database_stage(
    config: &CoordinatorConfig,
    locks: Locks,
    readiness: Readiness,
    early_health: Option<EarlyHealth>,
    shutdown: Shutdown,
) -> anyhow::Result<Option<Database>> {
    let options = PgConnectOptions::from_str(&config.database_url)
        .context("parsing the database url")?
        .application_name(POOL_APPLICATION_NAME);
    let pool = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect_with(options)
        .await
        .context("connecting to Postgres")?;
    // Before the gate: a database newer than this binary can never be migrated by it, so no waiting helps (exit 70).
    release_gate::refuse_newer_schema(
        kubeclaw_store::applied_schema_version_or_none(&pool)
            .await
            .context("reading the applied schema version")?,
        kubeclaw_store::known_schema_version(),
    )?;
    // The release gate and the mode gate (HA-D6): before the replica row exists, so a waiting binary shows no row.
    let Some(locks) = gate_stage(&pool, config, locks, &readiness, shutdown).await? else {
        return Ok(None);
    };
    kubeclaw_store::run_migrations(&pool)
        .await
        .context("running database migrations")?;
    let Locks {
        singleton,
        instance,
    } = locks;
    let replica = match instance {
        Some(held) => {
            let r = Replica::register(&pool, held, config, config.mode).await?;
            // Right after the row: a slow start (catalog and keyring loads, wiring, binds) must not leave the row older than 15 s or
            // the instance session unpinged. HA-D4 step 6 concerns claiming and work, not these loops. They end in `Replica::stop`.
            r.spawn_identity_loops(pool.clone(), crate::singleton::process_loss_action());
            Some(r)
        }
        None => None,
    };
    readiness.set_phase("starting");
    crate::db_metrics::set_pool(&pool);
    crate::outbox_metrics::spawn_sampler(pool.clone(), crate::outbox_metrics::SAMPLE_INTERVAL);
    // Spec V3: the dedicated readiness checker (own one-connection pool, outside the main pool's limit) starts before any listener
    // serves; `/readyz` on the blob listener reads its state.
    if let Err(e) = crate::readiness::spawn_checker(readiness.clone(), &config.database_url) {
        // The row is written: mark it stopped (and release the locks) before the error returns.
        if let Some(r) = replica {
            r.stop(&pool).await;
        }
        return Err(e.context("starting the readiness checker"));
    }
    // No approval sweep here: a live peer may own pending approvals. Recovery cancels the pending approvals of a dead owner's turns
    // (per recovered turn, and `cancel_pending_for_dead_owners`; docs/specs/2026-12-11-v2-coordinator-ha.md HA-D5).
    Ok(Some(Database {
        pool,
        readiness,
        singleton,
        replica,
        early_health,
    }))
}

/// [`open_database_with_tls`] with the listener TLS loaded from `config.listener_tls` here (tests; the binary passes the acceptor
/// `StartupParams` already loaded).
pub async fn open_database(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
) -> anyhow::Result<Opened> {
    match load_tls(config) {
        Ok(tls) => open_with(config, shutdown, tls, true).await,
        Err(()) => open_with(config, shutdown, None, false).await,
    }
}

/// Takes the locks (waiting while another coordinator holds the singleton lock; a shutdown signal during the wait is
/// [`Opened::Shutdown`]), binds the health-only listener (through `tls` when set), then connects, migrates, registers the replica,
/// starts the pool and outbox samplers and the readiness checker, and (single mode) sweeps stale pending approvals.
pub async fn open_database_with_tls(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> anyhow::Result<Opened> {
    open_with(config, shutdown, tls, true).await
}

async fn open_with(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
    bind_early: bool,
) -> anyhow::Result<Opened> {
    let Some(locks) = lock_stage(config, shutdown.clone()).await? else {
        return Ok(Opened::Shutdown);
    };
    let readiness = Readiness::new(crate::readiness::CHECK_INTERVAL);
    readiness.set_phase("migrating");
    let early_health = if bind_early {
        EarlyHealth::bind(config, tls, readiness.clone(), shutdown.clone()).await
    } else {
        None
    };
    let Some(database) = database_stage(config, locks, readiness, early_health, shutdown).await?
    else {
        return Ok(Opened::Shutdown);
    };
    Ok(Opened::Ready(Box::new(database)))
}

impl Database {
    /// Stops the replica (row `stopped_at`, locks released) for a startup error after `open_database`; the pool stays usable.
    pub async fn stop_replica(&mut self) {
        if let Some(r) = self.replica.take() {
            r.stop(&self.pool).await;
        }
    }
}

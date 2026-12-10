//! Stage 2 of startup: the locks, the early health listener, the database pool, migrations, the replica row and the readiness checker.
//!
//! Order (HA-D4, HA-D26), in both modes: the lock stage (single: the blocking singleton lock first, then the instance session; active:
//! the instance and leader sessions, no singleton lock), the pooler self-check, the instance lock; the health-only listener; the pool,
//! migrations, the replica row, the readiness checker and the samplers. A second pod waiting on the singleton lock binds nothing.

use anyhow::Context;
use kubeclaw_broker::shutdown::Shutdown;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

use super::EarlyHealth;
use crate::config::CoordinatorMode;
use crate::readiness::Readiness;
use crate::replica::{open_instance_session, InstanceLockHeld, Replica, StartupRefused};
use crate::singleton::{self, Acquired, SingletonLock};
use crate::CoordinatorConfig;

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
    Ready(Database),
    /// The shutdown signal arrived while waiting for the singleton lock: nothing was started, the caller exits 0.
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

/// HA-D4 steps 1 to 3. `None`: the shutdown signal arrived while waiting for the singleton lock. In single mode the blocking singleton
/// lock comes first (a newer pod never migrates or sweeps under a live coordinator, docs/specs/2026-12-02-v2-runtime-safety.md S13); in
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
        match singleton::acquire(&config.database_url, shutdown, None).await? {
            Acquired::Held(l) => singleton = Some(l),
            Acquired::Shutdown => return Ok(None),
        }
    }
    let mut session = open_instance_session(&config.database_url, Uuid::new_v4()).await?;
    if config.mode == CoordinatorMode::Active {
        session = session.open_leader(&config.database_url).await?;
    }
    if !session.pooler_ok().await? {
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

/// HA-D4 step 4: the health-only listener, with the readiness phase `migrating`. TLS follows the configuration; a TLS file that
/// cannot be loaded binds nothing (the real listener will fail on it as before).
async fn health_stage(
    config: &CoordinatorConfig,
    readiness: &Readiness,
    shutdown: Shutdown,
) -> Option<EarlyHealth> {
    readiness.set_phase("migrating");
    let tls = match &config.listener_tls {
        Some(f) => Some(
            crate::net::ListenerTls::load(&f.cert_file, &f.key_file)
                .ok()?
                .acceptor,
        ),
        None => None,
    };
    EarlyHealth::bind(config, tls, readiness.clone(), shutdown).await
}

/// HA-D4 step 5 and what follows: the pool, migrations, the replica row (after the migrations, so `schema_version` is the post-migration
/// value), phase `starting`, the readiness checker and the samplers.
async fn database_stage(
    config: &CoordinatorConfig,
    locks: Locks,
    readiness: Readiness,
    early_health: Option<EarlyHealth>,
) -> anyhow::Result<Database> {
    let pool = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    kubeclaw_store::run_migrations(&pool)
        .await
        .context("running database migrations")?;
    let Locks {
        singleton,
        instance,
    } = locks;
    let replica = match instance {
        Some(held) => Some(Replica::register(&pool, held, config, config.mode).await?),
        None => None,
    };
    readiness.set_phase("starting");
    crate::db_metrics::set_pool(&pool);
    crate::outbox_metrics::spawn_sampler(pool.clone(), crate::outbox_metrics::SAMPLE_INTERVAL);
    // Spec V3: the dedicated readiness checker (own one-connection pool, outside the main pool's limit) starts before any listener
    // serves; `/readyz` on the blob listener reads its state.
    crate::readiness::spawn_checker(readiness.clone(), &config.database_url)
        .context("starting the readiness checker")?;
    // No live approval registry survives a restart, so every `pending` approval row is stale. Single mode only: it is correct only
    // because no other coordinator is alive (the singleton lock taken in the lock stage, deploy/base/coordinator.yaml's one replica
    // with `Recreate`), so no peer can own a live pending approval (docs/specs/2026-11-20-v2-structured-approvals.md section 3). In
    // active mode a live peer may own pending approvals, so nothing is swept until R3 replaces this.
    if config.mode == CoordinatorMode::Single {
        crate::turn::approval_row::sweep_on_start(&pool).await;
    }
    Ok(Database {
        pool,
        readiness,
        singleton,
        replica,
        early_health,
    })
}

/// Takes the locks (waiting while another coordinator holds the singleton lock; a shutdown signal during the wait is
/// [`Opened::Shutdown`]), binds the health-only listener, then connects, migrates, registers the replica, starts the pool and outbox
/// samplers and the readiness checker, and (single mode) sweeps stale pending approvals.
pub async fn open_database(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
) -> anyhow::Result<Opened> {
    let Some(locks) = lock_stage(config, shutdown.clone()).await? else {
        return Ok(Opened::Shutdown);
    };
    let readiness = Readiness::new(crate::readiness::CHECK_INTERVAL);
    let early_health = health_stage(config, &readiness, shutdown).await;
    Ok(Opened::Ready(
        database_stage(config, locks, readiness, early_health).await?,
    ))
}

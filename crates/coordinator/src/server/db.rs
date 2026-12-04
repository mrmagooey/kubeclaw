//! Stage 2 of startup: the database pool, migrations and the readiness checker.

use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

use kubeclaw_broker::shutdown::Shutdown;

use crate::singleton::{self, Acquired, SingletonLock};
use crate::CoordinatorConfig;

/// What stage 2 produced.
pub struct Database {
    pub pool: PgPool,
    /// The readiness state the blob listener's `/readyz` reads.
    pub readiness: crate::readiness::Readiness,
    /// The singleton lock, held until the end of `serve` (`None` only with `CoordinatorConfig::singleton_lock` off, a test hook).
    pub singleton: Option<SingletonLock>,
}

/// What stage 2 ended in.
pub enum Opened {
    Ready(Database),
    /// The shutdown signal arrived while waiting for the singleton lock: nothing was started, the caller exits 0.
    Shutdown,
}

/// Takes the singleton lock (waiting while another coordinator holds it; a shutdown signal during the wait is [`Opened::Shutdown`]),
/// then connects, migrates, starts the pool and outbox samplers and the readiness checker, and sweeps stale pending approvals. The
/// lock comes first so a newer pod never migrates or sweeps under a live coordinator (docs/specs/2026-12-02-v2-runtime-safety.md S13).
pub async fn open_database(
    config: &CoordinatorConfig,
    shutdown: Shutdown,
) -> anyhow::Result<Opened> {
    let singleton = if config.singleton_lock {
        match singleton::acquire(&config.database_url, shutdown, None).await? {
            Acquired::Held(l) => Some(l),
            Acquired::Shutdown => return Ok(Opened::Shutdown),
        }
    } else {
        None
    };
    let pool = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    kubeclaw_store::run_migrations(&pool)
        .await
        .context("running database migrations")?;
    crate::db_metrics::set_pool(&pool);
    crate::outbox_metrics::spawn_sampler(pool.clone(), crate::outbox_metrics::SAMPLE_INTERVAL);
    // Spec V3: the dedicated readiness checker (own one-connection pool, outside the main pool's limit) starts before any listener
    // serves; `/readyz` on the blob listener reads its state.
    let readiness = crate::readiness::Readiness::new(crate::readiness::CHECK_INTERVAL);
    crate::readiness::spawn_checker(readiness.clone(), &config.database_url)
        .context("starting the readiness checker")?;
    // No live approval registry survives a restart, so every `pending` approval row is stale. Before any listener serves.
    // Correct only because no other coordinator is alive: the singleton lock taken above (one replica with `Recreate`,
    // deploy/base/coordinator.yaml, is the deployment's half), so no peer can own a live pending approval
    // (docs/specs/2026-11-20-v2-structured-approvals.md section 3).
    crate::turn::approval_row::sweep_on_start(&pool).await;
    Ok(Opened::Ready(Database {
        pool,
        readiness,
        singleton,
    }))
}

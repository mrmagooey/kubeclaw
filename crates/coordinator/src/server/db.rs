//! Stage 2 of startup: the database pool, migrations and the readiness checker.

use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

use crate::CoordinatorConfig;

/// What stage 2 produced.
pub struct Database {
    pub pool: PgPool,
    /// The readiness state the blob listener's `/readyz` reads.
    pub readiness: crate::readiness::Readiness,
}

/// Connects, migrates, starts the pool and outbox samplers, retention and the readiness checker, and
/// sweeps stale pending approvals.
pub async fn open_database(config: &CoordinatorConfig) -> anyhow::Result<Database> {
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
    crate::retention::spawn(
        pool.clone(),
        crate::retention::RetentionSettings::from_config(config),
        config.retention_tick_secs,
    );
    // Spec V3: the dedicated readiness checker (own one-connection pool, outside the main pool's limit) starts before any listener
    // serves; `/readyz` on the blob listener reads its state.
    let readiness = crate::readiness::Readiness::new(crate::readiness::CHECK_INTERVAL);
    crate::readiness::spawn_checker(readiness.clone(), &config.database_url)
        .context("starting the readiness checker")?;
    // No live approval registry survives a restart, so every `pending` approval row is stale. Before any listener serves.
    // Correct only because the coordinator is a single replica with strategy `Recreate` (deploy/base/coordinator.yaml), so no
    // peer can own a live pending approval (docs/specs/2026-11-20-v2-structured-approvals.md section 3).
    crate::turn::approval_row::sweep_on_start(&pool).await;
    Ok(Database { pool, readiness })
}

//! Service lifecycle (spec section 5.6). Delete order is ALWAYS backend first, then Postgres: a backend failure leaves the row
//! `deleting` (never minted) and the reaper retries. A user's rows may outlive the "user" row (migration 0035); the reaper finds
//! them by anti-join and deletes the backend value before the row, so no backend secret is ever orphaned.

use crate::supervise::PassResult;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::secret_meta;
use kubeclaw_store::service::{self, ServiceRow, ServiceScope, ServiceStatus};
use sqlx::PgPool;
use uuid::Uuid;

use super::writer::{SecretWriteError, SecretWriter};

/// How often `spawn_service_reaper` ticks (spec section 5.6).
pub const REAPER_INTERVAL: Duration = Duration::from_secs(60);
/// At most this many rows of each kind are handled per tick, so one tick stays short under a large backlog.
pub const BATCH: i64 = 100;
/// A user key younger than this is never swept as a stray (see the contract in `reap_once`).
const STRAY_GRACE: Duration = Duration::from_secs(10 * 60);

const ALL_STATUSES: &[ServiceStatus] = &[
    ServiceStatus::Pending,
    ServiceStatus::Active,
    ServiceStatus::Rejected,
    ServiceStatus::Disabled,
    ServiceStatus::Deleting,
];

#[derive(Clone)]
pub struct LifecycleDeps {
    pub pool: PgPool,
    pub writer: Arc<dyn SecretWriter>,
}

#[derive(Debug)]
pub enum LifecycleError {
    NotFound,
    Backend(SecretWriteError),
    /// A store failure BEFORE the row was marked `deleting`: nothing changed and nothing will retry.
    Store(String),
    /// A store failure AFTER the row was marked `deleting`: the reaper retries.
    Incomplete(String),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("service not found"),
            Self::Backend(e) => write!(f, "secret backend: {e}"),
            Self::Store(m) => write!(f, "store: {m}"),
            Self::Incomplete(m) => write!(f, "store (delete in progress): {m}"),
        }
    }
}

impl std::error::Error for LifecycleError {}

fn store<E: std::fmt::Display>(e: E) -> LifecycleError {
    LifecycleError::Store(e.to_string())
}

fn incomplete<E: std::fmt::Display>(e: E) -> LifecycleError {
    LifecycleError::Incomplete(e.to_string())
}

/// Every `(owner, key)` the backend may hold for this service: all users' keys on a template, the owner's key on an own service (even
/// when no metadata row exists: a `put` may have reached the backend before the upsert), nothing for a `shared` service (its secret is
/// independent and removed only by `secret rm`).
async fn bound_keys(
    pool: &PgPool,
    row: &ServiceRow,
) -> Result<Vec<(Uuid, String)>, LifecycleError> {
    match row.scope {
        ServiceScope::Shared => Ok(Vec::new()),
        ServiceScope::PerUser => {
            let key = row.id.to_string();
            let mut owners: Vec<Uuid> = sqlx::query_scalar(
                "SELECT owner_user_id FROM secret_meta WHERE key = $1 AND owner_user_id IS NOT NULL",
            )
            .bind(&key)
            .fetch_all(pool)
            .await
            .map_err(store)?;
            if let Some(owner) = row.owner_user_id {
                if !owners.contains(&owner) {
                    owners.push(owner);
                }
            }
            Ok(owners.into_iter().map(|o| (o, key.clone())).collect())
        }
    }
}

/// Deletes one backend key. `ReadOnlyBackend` (the broker's `file` backend, 409 `backend_read_only`) means the backend can hold no
/// managed key at all, so there is nothing to delete: that is success, not a failure to retry. Any other error is returned.
async fn delete_backend_key(
    writer: &dyn SecretWriter,
    owner: Uuid,
    key: &str,
) -> Result<(), LifecycleError> {
    match writer.delete(Some(owner), key).await {
        Ok(()) | Err(SecretWriteError::ReadOnlyBackend) => Ok(()),
        Err(e) => Err(LifecycleError::Backend(e)),
    }
}

/// Deletes the service: marks it `deleting` (so it is never minted again, whatever happens next), deletes every bound key from the
/// backend, then each key's metadata row, then the service row. Idempotent and safe to retry: the first backend failure returns
/// `Backend(..)` and leaves the row `deleting` for the reaper.
pub async fn delete_service(deps: &LifecycleDeps, id: Uuid) -> Result<(), LifecycleError> {
    let Some(row) = service::get_service(&deps.pool, id).await.map_err(store)? else {
        return Err(LifecycleError::NotFound);
    };
    service::set_service_status(&deps.pool, id, ALL_STATUSES, ServiceStatus::Deleting)
        .await
        .map_err(store)?;
    for (owner, key) in bound_keys(&deps.pool, &row).await.map_err(|e| match e {
        LifecycleError::Store(m) => LifecycleError::Incomplete(m),
        other => other,
    })? {
        delete_backend_key(deps.writer.as_ref(), owner, &key).await?;
        secret_meta::delete_secret_meta(&deps.pool, Some(owner), &key)
            .await
            .map_err(incomplete)?;
    }
    service::delete_service_row(&deps.pool, id)
        .await
        .map_err(incomplete)?;
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    /// `deleting` rows completed.
    pub services_deleted: usize,
    /// Services whose owner user no longer exists, completed.
    pub orphan_services: usize,
    /// User keys with no service or no owner, deleted.
    pub orphan_secrets: usize,
    /// Rows left for the next tick because a delete failed.
    pub failures: usize,
}

impl ReapReport {
    fn touched(&self) -> bool {
        *self != ReapReport::default()
    }
}

/// True when the whole backend is unreachable: no point in making more calls this phase.
fn backend_down(e: &LifecycleError) -> bool {
    matches!(e, LifecycleError::Backend(SecretWriteError::Unavailable(_)))
}

/// One reaper pass: (a) retry every `deleting` service, (b) delete the services of users that no longer exist, (c) delete user keys
/// whose service or owner is gone. Each item is independent: one failure is counted and the phase continues, EXCEPT that a phase
/// stops at the first `Unavailable` backend answer (the backend is down; 100 more calls would only fail slowly).
///
/// Poison rows: every selection is ordered least-recently-attempted first, and every failed attempt moves the row to the back
/// (`delete_service` touches `service.updated_at` before it calls the backend; a failed stray key gets its `secret_meta.updated_at`
/// touched), so rows that keep failing rotate behind healthy ones instead of filling every batch forever.
pub async fn reap_once(deps: &LifecycleDeps) -> Result<ReapReport, LifecycleError> {
    let mut report = ReapReport::default();

    let deleting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM service WHERE status = 'deleting' ORDER BY updated_at, id LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(store)?;
    for id in deleting {
        match delete_service(deps, id).await {
            Ok(()) => report.services_deleted += 1,
            Err(LifecycleError::NotFound) => {}
            Err(e) => {
                report.failures += 1;
                tracing::warn!(service = %id, error = %e, "service reaper: delete not finished; will retry");
                if backend_down(&e) {
                    break;
                }
            }
        }
    }

    // A failed attempt marks the row `deleting` (and touches it), so it moves to phase (a) of the next tick, behind older rows.
    let orphaned: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT s.id FROM service s
           WHERE s.owner_user_id IS NOT NULL AND s.status <> 'deleting'
             AND NOT EXISTS (SELECT 1 FROM "user" u WHERE u.id = s.owner_user_id)
           ORDER BY s.updated_at, s.id
           LIMIT $1"#,
    )
    .bind(BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(store)?;
    for id in orphaned {
        match delete_service(deps, id).await {
            Ok(()) => report.orphan_services += 1,
            Err(LifecycleError::NotFound) => {}
            Err(e) => {
                report.failures += 1;
                tracing::warn!(service = %id, error = %e, "service reaper: deleting an orphaned service failed; will retry");
                if backend_down(&e) {
                    break;
                }
            }
        }
    }

    // CONTRACT: a key's service row must be COMMITTED before the key is written (Task 9's store flow creates the service first).
    // This sweep deletes any user key with no service row or no owner, so a key written before its service row would be reaped
    // while the service is still being created. The grace window is only a backstop for that ordering (and for clock skew), not a
    // substitute for it.
    let stray: Vec<(Uuid, String)> = sqlx::query_as(
        r#"SELECT m.owner_user_id, m.key FROM secret_meta m
           WHERE m.owner_user_id IS NOT NULL
             AND m.updated_at < now() - make_interval(secs => $2)
             AND (NOT EXISTS (SELECT 1 FROM "user" u WHERE u.id = m.owner_user_id)
                  OR NOT EXISTS (SELECT 1 FROM service s WHERE s.id::text = m.key))
           ORDER BY m.updated_at, m.owner_user_id, m.key
           LIMIT $1"#,
    )
    .bind(BATCH)
    .bind(STRAY_GRACE.as_secs_f64())
    .fetch_all(&deps.pool)
    .await
    .map_err(store)?;
    for (owner, key) in stray {
        let result = async {
            delete_backend_key(deps.writer.as_ref(), owner, &key).await?;
            secret_meta::delete_secret_meta(&deps.pool, Some(owner), &key)
                .await
                .map_err(store)
        }
        .await;
        match result {
            Ok(_) => report.orphan_secrets += 1,
            Err(e) => {
                report.failures += 1;
                tracing::warn!(owner = %owner, key = %key, error = %e, "service reaper: deleting an orphaned user key failed; will retry");
                if backend_down(&e) {
                    break;
                }
                // The key itself is the problem: send it to the back (it re-enters after the grace window).
                let _ = sqlx::query(
                    "UPDATE secret_meta SET updated_at = now() WHERE owner_user_id = $1 AND key = $2",
                )
                .bind(owner)
                .bind(&key)
                .execute(&deps.pool)
                .await;
            }
        }
    }
    Ok(report)
}

pub fn spawn_service_reaper(deps: LifecycleDeps) -> tokio::task::JoinHandle<()> {
    spawn_service_reaper_with_interval(deps, REAPER_INTERVAL)
}

/// The loop behind `spawn_service_reaper`, with the period injectable. The first pass runs at once (rows orphaned before a restart),
/// a panic inside a pass is logged and the loop continues.
pub fn spawn_service_reaper_with_interval(
    deps: LifecycleDeps,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("service_reaper", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(reap_once(&deps)).catch_unwind().await {
                Ok(Ok(report)) => {
                    handle.pass(PassResult::Ok);
                    if report.touched() {
                        tracing::info!(?report, "service reaper pass");
                    }
                }
                Ok(Err(e)) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = %e, "service reaper pass failed")
                }
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "service reaper pass panicked; continuing"
                    )
                }
            }
        }
    })
}

//! The hourly prune of shared admin state (HA-D7, HA-D19; R5): expired admin sessions and idle login and approval-code limiter rows.
//! Lookups never trust an expired row (`expires_at > now()`), so a missed prune is hygiene only. The deletes are idempotent, but the
//! loop is leader-gated like every loop that acts outside a transaction: a pass goes through `LeaderGate::pass`, which verifies
//! leadership once before the deletes, and a follower reports an `ok` pass and deletes nothing.

use crate::leader::LeaderGate;
use crate::supervise::{LoopHandle, PassResult};
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::{admin_session, code_attempt, login_attempt};
use sqlx::PgPool;
use std::time::Duration;

/// Time between passes.
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// Delay of the first pass after the loop starts.
pub const FIRST_PASS: Duration = Duration::from_secs(300);

/// How many rows one pass deleted from each table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneCounts {
    pub sessions: u64,
    pub login: u64,
    pub code: u64,
}

/// One store call per table; the first error ends the pass.
pub async fn prune_once(pool: &PgPool) -> anyhow::Result<PruneCounts> {
    Ok(PruneCounts {
        sessions: admin_session::prune_expired(pool).await?,
        login: login_attempt::prune_idle(pool).await?,
        code: code_attempt::prune_idle(pool).await?,
    })
}

/// One gated pass of `handle`: a follower records `ok` and deletes nothing.
pub async fn pass(pool: &PgPool, gate: &LeaderGate, handle: &LoopHandle) {
    gate.pass(handle, || async {
        match prune_once(pool).await {
            Ok(c) => {
                if c != PruneCounts::default() {
                    tracing::info!(
                        sessions = c.sessions,
                        login = c.login,
                        code = c.code,
                        "pruned admin state"
                    );
                }
                PassResult::Ok
            }
            Err(e) => {
                tracing::warn!(error = ?e, "admin state prune failed; retried next hour");
                PassResult::Failed
            }
        }
    })
    .await;
}

/// Starts the supervised `admin_state_prune` loop: the first pass after [`FIRST_PASS`], then every [`PRUNE_EVERY`], until `shutdown`.
pub fn spawn(pool: PgPool, gate: LeaderGate, shutdown: Shutdown) {
    crate::supervise::spawn_loop("admin_state_prune", move |handle| async move {
        let mut stop = Box::pin(shutdown.wait());
        let mut wait = FIRST_PASS;
        loop {
            tokio::select! {
                _ = &mut stop => {
                    handle.finish();
                    return;
                }
                _ = tokio::time::sleep(wait) => {}
            }
            pass(&pool, &gate, &handle).await;
            wait = PRUNE_EVERY;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedule_is_five_minutes_then_hourly() {
        assert_eq!(FIRST_PASS, Duration::from_secs(300));
        assert_eq!(PRUNE_EVERY, Duration::from_secs(3600));
    }

    #[tokio::test]
    async fn prune_once_reports_the_counts_of_each_table() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let user: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO "user" (username, status) VALUES ('prune-unit', 'active') RETURNING id"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        for h in [[1u8], [2u8]] {
            sqlx::query("INSERT INTO admin_session (token_hash, principal, issued_at, expires_at) VALUES ($1, $2, now() - interval '2 hours', now() - interval '1 hour')")
                .bind(h.to_vec())
                .bind(user)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO login_attempt (key, updated_at) VALUES ('user:a', now() - interval '1 day')")
            .execute(&pool)
            .await
            .unwrap();
        for k in ["code:a", "code:b", "code:c"] {
            sqlx::query(
                "INSERT INTO code_attempt (key, updated_at) VALUES ($1, now() - interval '1 day')",
            )
            .bind(k)
            .execute(&pool)
            .await
            .unwrap();
        }
        let counts = prune_once(&pool).await.unwrap();
        assert_eq!(
            counts,
            PruneCounts {
                sessions: 2,
                login: 1,
                code: 3
            }
        );
        assert_eq!(prune_once(&pool).await.unwrap(), PruneCounts::default());
    }
}

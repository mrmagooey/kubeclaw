//! Connection-level statements with no table: the readiness ping and the database clock.

use sqlx::PgExecutor;

/// `SELECT 1`: succeeds iff the executor can run a statement. Returns the raw `sqlx::Error` so a caller can report it
/// as the driver phrased it.
pub async fn ping(executor: impl PgExecutor<'_>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(executor).await?;
    Ok(())
}

/// Postgres's own `now()` (the transaction start time).
pub async fn now(executor: impl PgExecutor<'_>) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(executor)
        .await?;
    Ok(now)
}

/// Attempts an idempotent whole-transaction operation gets: the first plus two retries on a lock-order conflict.
pub const TX_RETRY_ATTEMPTS: u32 = 3;

/// True for SQLSTATE 40P01 (`deadlock_detected`) and 40001 (`serialization_failure`): Postgres rolled the transaction back to break a
/// lock cycle, and running the whole transaction again is safe.
pub fn is_retryable_sqlstate(code: Option<&str>) -> bool {
    matches!(code, Some("40P01" | "40001"))
}

/// [`is_retryable_sqlstate`] for an `sqlx::Error`.
pub fn is_retryable_sqlx(e: &sqlx::Error) -> bool {
    is_retryable_sqlstate(e.as_database_error().and_then(|d| d.code()).as_deref())
}

/// [`is_retryable_sqlx`] for an `anyhow` chain (a context-wrapped `sqlx::Error` anywhere in it).
pub fn is_retryable_anyhow(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>()
            .is_some_and(is_retryable_sqlx)
    })
}

/// Runs `op` (one whole transaction, begin to commit; it must be idempotent) up to [`TX_RETRY_ATTEMPTS`] times, again only while the error
/// is `retryable`. A short growing pause separates attempts so the winner of the lock cycle can commit.
pub async fn retry_tx<T, E, F, Fut>(retryable: impl Fn(&E) -> bool, mut op: F) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Err(e) if attempt < TX_RETRY_ATTEMPTS && retryable(&e) => {
                tracing::warn!(attempt, "transaction rolled back by a lock conflict (deadlock or serialization failure); retrying");
                tokio::time::sleep(std::time::Duration::from_millis(50 * u64::from(attempt))).await;
                attempt += 1;
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn only_deadlock_and_serialization_codes_are_retryable() {
        assert!(is_retryable_sqlstate(Some("40P01")));
        assert!(is_retryable_sqlstate(Some("40001")));
        for other in ["23505", "23503", "57014", "40002", "55P03", ""] {
            assert!(!is_retryable_sqlstate(Some(other)), "{other}");
        }
        assert!(!is_retryable_sqlstate(None));
        assert!(!is_retryable_sqlx(&sqlx::Error::RowNotFound));
        assert!(!is_retryable_anyhow(
            &anyhow::anyhow!("plain").context("erase: x")
        ));
    }

    #[tokio::test]
    async fn retries_a_retryable_error_up_to_three_attempts_and_never_a_permanent_one() {
        let n = AtomicU32::new(0);
        let r: Result<u32, &str> = retry_tx(
            |e: &&str| *e == "deadlock",
            || async {
                if n.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err("deadlock")
                } else {
                    Ok(7)
                }
            },
        )
        .await;
        assert_eq!(
            (r, n.load(Ordering::SeqCst)),
            (Ok(7), 3),
            "succeeds on the third attempt"
        );

        let n = AtomicU32::new(0);
        let r: Result<u32, &str> = retry_tx(
            |e: &&str| *e == "deadlock",
            || async {
                n.fetch_add(1, Ordering::SeqCst);
                Err("deadlock")
            },
        )
        .await;
        assert_eq!(
            (r, n.load(Ordering::SeqCst)),
            (Err("deadlock"), 3),
            "gives up after three attempts"
        );

        let n = AtomicU32::new(0);
        let r: Result<u32, &str> = retry_tx(
            |e: &&str| *e == "deadlock",
            || async {
                n.fetch_add(1, Ordering::SeqCst);
                Err("constraint")
            },
        )
        .await;
        assert_eq!(
            (r, n.load(Ordering::SeqCst)),
            (Err("constraint"), 1),
            "a permanent error is not retried"
        );
    }
}

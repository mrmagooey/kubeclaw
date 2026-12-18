//! Database-backed readiness (spec V3, V13). A registered loop (`readiness_checker`) pings Postgres over its own one-connection pool
//! and records the outcome in a [`Readiness`]; `GET /readyz` ([`crate::net::readyz_router`]) reads only that state, so a saturated
//! main pool never makes the pod unready and a probe never touches the database.
//!
//! Rules: unready until the first success; unready after [`FAILURES_TO_UNREADY`] consecutive failures; any success makes it ready
//! and resets the count; unready when the last completed check (success or failure) is older than [`STALE_INTERVALS`] intervals, so
//! a dead checker cannot hold the pod ready.

use crate::supervise::{self, PassResult};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The production check interval.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(3);
/// Deadline of one `SELECT 1` (also the checker pool's `acquire_timeout`).
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(1);
/// The `application_name` of the checker's connection.
pub const APPLICATION_NAME: &str = "kubeclaw-readiness";
/// Consecutive failures that make the state unready.
pub const FAILURES_TO_UNREADY: u32 = 3;
/// A last completed check older than this many intervals makes the state unready.
pub const STALE_INTERVALS: u32 = 3;

#[derive(Debug)]
struct State {
    ready: bool,
    failures: u32,
    last_check: Option<Instant>,
    /// The startup phase last named by [`Readiness::set_phase`]; setting one also arms the `started` latch requirement.
    phase: Option<&'static str>,
    /// Whether `serve` has marked the coordinator started. Only consulted once a phase was set (a `Readiness` that never had one
    /// follows the database check alone, as before).
    started: bool,
    /// Set by [`Readiness::mark_draining`] (HA-D22): the replica is draining, so it answers not-ready for good.
    draining: bool,
}

/// Shared readiness state (cheap to clone).
#[derive(Debug, Clone)]
pub struct Readiness {
    inner: Arc<Mutex<State>>,
    interval: Duration,
}

impl Readiness {
    /// Starts unready. `interval` is the checker's period (the staleness bound is `STALE_INTERVALS` times it).
    pub fn new(interval: Duration) -> Self {
        Readiness {
            inner: Arc::new(Mutex::new(State {
                ready: false,
                failures: 0,
                last_check: None,
                phase: None,
                started: false,
                draining: false,
            })),
            interval,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn record_success(&self, now: Instant) {
        let mut s = self.state();
        s.ready = true;
        s.failures = 0;
        s.last_check = Some(now);
    }

    pub fn record_failure(&self, now: Instant) {
        let mut s = self.state();
        s.failures = s.failures.saturating_add(1);
        if s.failures >= FAILURES_TO_UNREADY {
            s.ready = false;
        }
        s.last_check = Some(now);
    }

    /// Names the startup phase (`/readyz` answers `starting: <phase>` until [`mark_started`](Self::mark_started)). The first call also
    /// makes readiness wait for that latch.
    pub fn set_phase(&self, phase: &'static str) {
        self.state().phase = Some(phase);
    }

    /// The latch: `serve` calls it right before it awaits the gRPC server. Idempotent.
    pub fn mark_started(&self) {
        self.state().started = true;
    }

    /// The drain began: `/readyz` answers 503 `draining` from now on, whatever the database checks say. Idempotent, never undone.
    pub fn mark_draining(&self) {
        self.state().draining = true;
    }

    pub fn is_draining(&self) -> bool {
        self.state().draining
    }

    /// The startup phase while the coordinator has not started (`None` once it has, or when no phase was ever set).
    pub fn starting_phase(&self) -> Option<&'static str> {
        let s = self.state();
        if s.started {
            None
        } else {
            s.phase
        }
    }

    pub fn is_ready(&self, now: Instant) -> bool {
        let s = self.state();
        if s.draining || (s.phase.is_some() && !s.started) {
            return false;
        }
        let Some(last) = s.last_check else {
            return false;
        };
        s.ready && now.saturating_duration_since(last) <= self.interval * STALE_INTERVALS
    }
}

/// Starts the `readiness_checker` loop: its own pool (max 1 connection, lazy, `acquire_timeout` 1 s) pings `SELECT 1` every
/// `readiness.interval()` under a 1 s timeout. The loop never ends on its own.
pub fn spawn_checker(
    readiness: Readiness,
    database_url: &str,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let options = sqlx::postgres::PgConnectOptions::from_str(database_url)?
        .application_name(APPLICATION_NAME);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(CHECK_TIMEOUT)
        .connect_lazy_with(options);
    Ok(supervise::spawn_loop(
        "readiness_checker",
        |handle| async move {
            let mut tick = tokio::time::interval(readiness.interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut episode = supervise::FailureEpisode::default();
            loop {
                tick.tick().await;
                let ping =
                    tokio::time::timeout(CHECK_TIMEOUT, kubeclaw_store::db::ping(&pool)).await;
                let error = match &ping {
                    Ok(Ok(_)) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some("timed out".to_string()),
                };
                log_transition(episode.observe(error.is_some()), error.as_deref());
                if error.is_none() {
                    readiness.record_success(Instant::now());
                    handle.pass(PassResult::Ok);
                } else {
                    readiness.record_failure(Instant::now());
                    handle.pass(PassResult::Failed);
                }
            }
        },
    ))
}

/// One warn when the database checks start failing (with the error), one info when they recover; nothing in between, so a database
/// that stays down logs once rather than every interval.
fn log_transition(t: supervise::Transition, error: Option<&str>) {
    match t {
        supervise::Transition::Failed => {
            tracing::warn!(error = error.unwrap_or(""), "readiness check failed; the pod stays unready until the database answers");
        }
        supervise::Transition::Recovered => tracing::info!("readiness check recovered"),
        supervise::Transition::Unchanged => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    const I: Duration = Duration::from_secs(3);

    #[test]
    fn starts_unready_and_the_first_success_makes_it_ready() {
        let r = Readiness::new(I);
        let t = Instant::now();
        assert!(!r.is_ready(t));
        r.record_success(t);
        assert!(r.is_ready(t));
    }

    #[test]
    fn two_failures_stay_ready_and_the_third_makes_it_unready() {
        let r = Readiness::new(I);
        let t = Instant::now();
        r.record_success(t);
        r.record_failure(t);
        r.record_failure(t);
        assert!(r.is_ready(t));
        r.record_failure(t);
        assert!(!r.is_ready(t));
    }

    #[test]
    fn a_success_recovers_and_resets_the_failure_count() {
        let r = Readiness::new(I);
        let t = Instant::now();
        r.record_success(t);
        for _ in 0..3 {
            r.record_failure(t);
        }
        assert!(!r.is_ready(t));
        r.record_success(t);
        assert!(r.is_ready(t));
        r.record_failure(t);
        r.record_failure(t);
        assert!(r.is_ready(t), "the count restarted after the success");
    }

    #[test]
    fn failures_before_any_success_stay_unready() {
        let r = Readiness::new(I);
        let t = Instant::now();
        r.record_failure(t);
        assert!(!r.is_ready(t));
    }

    #[test]
    fn a_stale_last_check_is_unready() {
        let r = Readiness::new(I);
        let t = Instant::now();
        r.record_success(t);
        assert!(r.is_ready(t + I * 3));
        assert!(!r.is_ready(t + I * 3 + Duration::from_millis(1)));
        r.record_success(t + I * 4);
        assert!(r.is_ready(t + I * 4));
    }

    async fn status(r: &Readiness) -> (StatusCode, String) {
        let resp = crate::net::readyz_router(r.clone())
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let st = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        (st, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_phase_is_the_503_body_until_started() {
        let r = Readiness::new(I);
        r.set_phase("migrating");
        assert_eq!(
            status(&r).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "starting: migrating".into()
            )
        );
        r.set_phase("starting");
        assert_eq!(status(&r).await.1, "starting: starting");
        r.mark_started();
        assert_eq!(
            status(&r).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "database unavailable".into()
            )
        );
    }

    #[test]
    fn ready_requires_the_started_latch_even_after_a_check_succeeds() {
        let r = Readiness::new(I);
        let t = Instant::now();
        r.set_phase("starting");
        r.record_success(t);
        assert!(!r.is_ready(t));
        r.mark_started();
        assert!(r.is_ready(t));
    }

    #[tokio::test]
    async fn with_no_phase_the_body_is_still_database_unavailable() {
        let r = Readiness::new(I);
        r.mark_started();
        assert_eq!(
            status(&r).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "database unavailable".into()
            )
        );
    }

    #[tokio::test]
    async fn readyz_is_503_until_ready_then_200() {
        let r = Readiness::new(I);
        assert_eq!(
            status(&r).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "database unavailable".into()
            )
        );
        r.record_success(Instant::now());
        assert_eq!(status(&r).await, (StatusCode::OK, "ok".into()));
        for _ in 0..3 {
            r.record_failure(Instant::now());
        }
        assert_eq!(status(&r).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }
}

//! G6c: the background capability prober (docs/specs/2026-10-08-v2-capability-health.md section 7). Every tick it re-reads
//! the manifest list and dials each capability with `initialize` + `tools/list` ONLY, carrying a probe identity token. There
//! is no code path from here to `tools/call`: the prober holds the client as the trait object and calls `list_tools_report_at`.
//! A successful listing is also recorded as the capability's tool surface, and drift of pinned tools is audited
//! (docs/specs/2026-11-09-v2-capability-tools.md section 6); the surface is advisory and never affects health or enforcement.
use super::health::{observe, CapabilityHealth, Observation, Source};
use super::tool_policy::{build_surface, drift_events, ToolSurface};
use super::{CapabilityClient, ErrorClass, ListReport};
use futures::StreamExt;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::KeyRing;
use kubeclaw_store::capability::CapabilityRow;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

/// `interval` defaults to 30 s; the binary takes it from `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` (test-only), the rest stay default.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    pub interval: Duration,
    pub jitter: f64,
    pub first_tick_max: Duration,
    pub concurrency: usize,
    pub timeout: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        ProbeConfig {
            interval: Duration::from_secs(30),
            jitter: 0.2,
            first_tick_max: Duration::from_secs(5),
            concurrency: 8,
            timeout: Duration::from_secs(5),
        }
    }
}

impl ProbeConfig {
    /// Clarification (d): the probe's timeout plus 5 s.
    pub fn token_ttl(&self) -> Duration {
        self.timeout + Duration::from_secs(5)
    }
}

/// `unit` is uniform in `[0, 1)`: the wait is uniform in `interval * (1 +- jitter)`.
pub fn next_wait(cfg: &ProbeConfig, unit: f64) -> Duration {
    let unit = unit.clamp(0.0, 1.0);
    cfg.interval
        .mul_f64((1.0 - cfg.jitter + 2.0 * cfg.jitter * unit).max(0.0))
}

/// The sleep before the next tick, scheduled from the START of the previous one: an overrunning tick waits zero.
pub fn wait_after_tick(cfg: &ProbeConfig, unit: f64, elapsed: Duration) -> Duration {
    next_wait(cfg, unit).saturating_sub(elapsed)
}

pub fn first_delay(cfg: &ProbeConfig, unit: f64) -> Duration {
    cfg.first_tick_max.mul_f64(unit.clamp(0.0, 1.0))
}

async fn probe_one(
    pool: &PgPool,
    health: &CapabilityHealth,
    client: &dyn CapabilityClient,
    keyring: &KeyRing,
    cfg: &ProbeConfig,
    row: CapabilityRow,
) -> bool {
    // Read BEFORE dialling: a re-PUT during the probe bumps the epoch and this observation is dropped (SD5).
    let epoch = health.epoch(&row.name);
    let target = match client.target_for(&row.endpoint, row.upstream.as_ref()) {
        Ok(t) => t,
        Err(e) => {
            // A capability whose upstream cannot be resolved is unusable, deterministically: record it so the admin view shows
            // why, rather than leaving it `unknown` for ever.
            tracing::warn!(error = ?e, capability = ?row.name, "resolving the capability transport failed");
            health.record(
                &row.name,
                epoch,
                Observation::Failure(ErrorClass::Unclassified, None),
            );
            return true;
        }
    };
    let token = if target.is_broker() {
        String::new()
    } else {
        match keyring.mint_probe_identity(&row.name, cfg.token_ttl()) {
            Ok(t) => t,
            Err(e) => {
                // A skipped probe records NOTHING: a failed measurement must not return a plausible value.
                tracing::warn!(error = ?e, capability = ?row.name, "minting the probe identity failed; probe skipped");
                return false;
            }
        }
    };
    let outcome =
        tokio::time::timeout(cfg.timeout, client.list_tools_report_at(&target, &token)).await;
    let observation = match &outcome {
        Ok(result) => observe(result, Source::Probe),
        Err(_) => Some(Observation::Failure(ErrorClass::Timeout, None)),
    };
    if let Some(obs) = observation {
        health.record(&row.name, epoch, obs);
    }
    // The surface is the admin's view of what the server listed (spec section 6): written only on a successful listing, and only
    // if no re-PUT bumped the epoch since the manifest row was read. It is never used for enforcement.
    if let Ok(Ok(report)) = &outcome {
        if health.epoch(&row.name) == epoch {
            record_surface(pool, &row, report).await;
        }
    }
    true
}

/// Stores the surface and, when the row changed, audits drift of pinned tools. Failures only log: the surface is advisory.
async fn record_surface(pool: &PgPool, row: &CapabilityRow, report: &ListReport) {
    let surface = build_surface(
        &row.name,
        row.tools.as_ref(),
        &report.tools,
        report.complete,
    );
    let value = match serde_json::to_value(&surface) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = ?e, capability = ?row.name, "serialising the tool surface failed");
            return;
        }
    };
    let prior = match kubeclaw_store::capability_health::write_tool_surface(pool, &row.name, &value)
        .await
    {
        Ok(None) => return, // identical, or no health row yet: nothing changed
        Ok(Some(prior)) => prior,
        Err(e) => {
            tracing::warn!(error = ?e, capability = ?row.name, "writing the tool surface failed");
            return;
        }
    };
    let prior: Option<ToolSurface> = prior.and_then(|v| serde_json::from_value(v).ok());
    for d in drift_events(row.tools.as_ref(), prior.as_ref(), &surface) {
        let reason = format!(
            "capability.tool_drift tool={} expected={} seen={}",
            kubeclaw_store::audit::scrub_audit_text(&d.tool, 64),
            d.expected,
            d.seen
        );
        let resource = format!("capability:{}", row.name);
        if let Err(e) =
            kubeclaw_store::audit::insert_system_audit(pool, &resource, &reason, None).await
        {
            tracing::warn!(error = ?e, capability = ?row.name, "writing the tool drift audit row failed");
        }
    }
}

/// One tick: probes every registered capability (including the ones the breaker is hiding: that is how they recover) with
/// bounded concurrency. Returns how many were actually dialled (a capability whose probe identity could not be minted is
/// skipped and not counted).
pub async fn probe_once(
    pool: &PgPool,
    health: &CapabilityHealth,
    client: &dyn CapabilityClient,
    keyring: &KeyRing,
    cfg: &ProbeConfig,
) -> anyhow::Result<usize> {
    // Re-read every tick: a deleted name is never probed, a re-endpointed one is picked up at once.
    let rows = kubeclaw_store::capability::load_all_capability_manifests(pool).await?;
    let probed = futures::stream::iter(rows)
        .map(|row| probe_one(pool, health, client, keyring, cfg, row))
        .buffer_unordered(cfg.concurrency.max(1))
        .filter(|dialled| futures::future::ready(*dialled))
        .count()
        .await;
    Ok(probed)
}

/// The long-running task `main` spawns. The first tick is a random 0-`first_tick_max` after start (SD11); ticks are
/// scheduled from the tick START, so a tick that overruns starts the next immediately. Stops on `shutdown`.
///
/// Reports to the `capability_prober` loop (registered when this is called): a pass is a tick, `failed` when the manifest list could
/// not be read (a single capability's failed probe is the health tracker's business, not the loop's). Leader duty (HA-D7): the pass runs
/// through `gate.pass`, so a follower reports `ok` and dials nothing.
pub fn run_capability_prober(
    pool: PgPool,
    health: CapabilityHealth,
    client: Arc<dyn CapabilityClient>,
    keyring: KeyRing,
    cfg: ProbeConfig,
    gate: crate::leader::LeaderGate,
    shutdown: Shutdown,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    // Subscribed now, so a promotion between the spawn and the first tick is seen.
    let mut promotions = gate.promotions();
    crate::supervise::guarded("capability_prober", move |handle| async move {
        let mut wait = first_delay(&cfg, rand::random::<f64>());
        // The in-memory health is stale whenever this process takes the lead (the old leader wrote the rows): reload as the leader, inside
        // the pass and before its first probe, and retry each tick until the read succeeds (a failed reload skips that pass's probe).
        // Already leader at start reloads once too: the rows may have changed since the load at startup. Single mode does the same,
        // one harmless extra read of rows it loaded moments earlier.
        let mut reload_due = gate.is_leader();
        loop {
            tokio::select! {
                _ = shutdown.clone().wait() => { handle.finish(); return; }
                _ = tokio::time::sleep(wait) => {}
            }
            let started = tokio::time::Instant::now();
            if promotions.has_changed().unwrap_or(false) {
                promotions.mark_unchanged();
                reload_due = true;
            }
            tokio::select! {
                _ = shutdown.clone().wait() => { handle.finish(); return; }
                // A follower's tick dials nothing and reports an `ok` pass (HA-D7: the leader alone probes).
                _ = gate.pass(&handle, || async {
                    if reload_due {
                        match health.reload().await {
                            Ok(()) => reload_due = false,
                            Err(e) => {
                                tracing::warn!(error = ?e, "reloading capability health on taking the lead failed; no probe this tick, retried next tick");
                                return crate::supervise::PassResult::Failed;
                            }
                        }
                    }
                    match probe_once(&pool, &health, client.as_ref(), &keyring, &cfg).await {
                        Ok(_) => crate::supervise::PassResult::Ok,
                        Err(e) => {
                            tracing::warn!(error = ?e, "capability probe tick failed (could not read the manifest list)");
                            crate::supervise::PassResult::Failed
                        }
                    }
                }) => {}
            }
            wait = wait_after_tick(&cfg, rand::random::<f64>(), started.elapsed());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_the_spec_constants() {
        let c = ProbeConfig::default();
        assert_eq!(c.interval, Duration::from_secs(30));
        assert_eq!(c.first_tick_max, Duration::from_secs(5));
        assert_eq!((c.concurrency, c.timeout), (8, Duration::from_secs(5)));
        assert!((c.jitter - 0.2).abs() < f64::EPSILON);
        assert_eq!(
            c.token_ttl(),
            Duration::from_secs(10),
            "timeout + 5 s (clarification (d))"
        );
    }

    #[test]
    fn next_wait_stays_within_the_jitter_band() {
        let c = ProbeConfig::default();
        assert_eq!(next_wait(&c, 0.0), Duration::from_secs(24));
        assert_eq!(next_wait(&c, 0.5), Duration::from_secs(30));
        assert!(next_wait(&c, 0.999_999) < Duration::from_secs(36) + Duration::from_millis(1));
        for i in 0..=100 {
            let w = next_wait(&c, f64::from(i) / 101.0);
            assert!(
                w >= Duration::from_secs(24) && w <= Duration::from_secs(36),
                "{w:?}"
            );
        }
    }

    #[test]
    fn next_wait_clamps_a_unit_outside_zero_one() {
        let c = ProbeConfig::default();
        assert_eq!(next_wait(&c, -5.0), Duration::from_secs(24));
        assert_eq!(next_wait(&c, 7.0), Duration::from_secs(36));
        assert_eq!(next_wait(&c, f64::NEG_INFINITY), Duration::from_secs(24));
    }

    #[test]
    fn a_tick_that_overruns_its_interval_starts_the_next_immediately() {
        let c = ProbeConfig::default();
        assert_eq!(
            wait_after_tick(&c, 0.5, Duration::from_secs(50)),
            Duration::ZERO
        );
        assert_eq!(
            wait_after_tick(&c, 0.5, Duration::from_secs(10)),
            Duration::from_secs(20)
        );
    }

    #[test]
    fn the_probe_subject_can_never_be_a_principal_id() {
        // `PrincipalId` is a Uuid and the gateway parses a delegation `sub` with `Uuid::parse_str` (gateway/mcp.rs, tasks.rs,
        // mod.rs): a probe token fails closed there (spec section 8). The broker crate has no `uuid` dependency; this crate does.
        assert!(uuid::Uuid::parse_str(kubeclaw_broker::PROBE_SUBJECT).is_err());
    }

    #[test]
    fn the_first_tick_is_within_the_first_five_seconds() {
        let c = ProbeConfig::default();
        assert_eq!(first_delay(&c, 0.0), Duration::ZERO);
        assert!(first_delay(&c, 0.999) < Duration::from_secs(5));
    }
}

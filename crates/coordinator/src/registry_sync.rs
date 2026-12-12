//! The registry generation poller (HA-D8, HA-D20; R5). Every registry write bumps `registry_generation` in its own transaction; each
//! replica reads that one row every [`REGISTRY_POLL`] and, when it moved, drops what it cached from the registry: the listing cache,
//! the capability health entries whose row vanished, and the `acks` flags. Credentials, grants and approvals are never cached, so
//! nothing here is a security boundary; the staleness bound is the poll period (about the signal-poll interval once R6 wires `poke`).
//!
//! Capability health is polled separately from the generation: the leader's prober writes health rows WITHOUT a bump (a bump per
//! probe would clear every replica's listing cache every 30 s), so a FOLLOWER reloads the rows on every tick. The leader must not: its
//! in-memory counters run ahead of the throttled rows, and a reload would roll them back.

use crate::capability::health::CapabilityHealth;
use crate::channel::registry::ConnectionRegistry;
use crate::gateway::listing::ListingCache;
use crate::leader::LeaderGate;
use crate::supervise::PassResult;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::registry_generation;
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// How often a replica reads the generation (the staleness bound of every cache that follows it).
pub const REGISTRY_POLL: Duration = Duration::from_secs(5);

/// The per-replica caches the generation invalidates.
#[derive(Clone)]
pub struct SyncTargets {
    pub health: Arc<CapabilityHealth>,
    pub listings: Arc<ListingCache>,
    pub channels: Arc<ConnectionRegistry>,
}

/// What one [`RegistrySync::tick`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// The generation is the one already applied.
    Unchanged,
    /// The generation moved to this value and every cache was refreshed.
    Applied(i64),
}

pub struct RegistrySync {
    pool: PgPool,
    targets: SyncTargets,
    gate: LeaderGate,
    period: Duration,
    /// The last generation fully applied; `None` until [`prime`](Self::prime) or the first tick.
    seen: Mutex<Option<i64>>,
    wake: Notify,
    /// Makes the follower's health reload fail (tests only).
    #[cfg(test)]
    fail_reload: std::sync::atomic::AtomicBool,
}

impl RegistrySync {
    /// A poller with the default period. Production never primes: the first tick applies unconditionally, after the wiring's own
    /// initial loads (acks flags, health), so a write landing before it is applied too.
    pub fn new(pool: PgPool, targets: SyncTargets, gate: LeaderGate) -> Arc<Self> {
        Arc::new(RegistrySync {
            pool,
            targets,
            gate,
            period: REGISTRY_POLL,
            seen: Mutex::new(None),
            wake: Notify::new(),
            #[cfg(test)]
            fail_reload: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Replaces the poll period (tests only). Panics if the handle is shared, so call it before the handle is cloned.
    #[doc(hidden)]
    pub fn with_period(self: Arc<Self>, period: Duration) -> Arc<Self> {
        let mut this = Arc::try_unwrap(self)
            .unwrap_or_else(|_| panic!("with_period called on a shared handle"));
        this.period = period;
        Arc::new(this)
    }

    /// Reads the generation now and records it as seen, so everything the generation has produced since is applied by the next tick.
    /// Tests only (production lets the first tick apply unconditionally); it stays public because integration tests call it.
    #[doc(hidden)]
    pub async fn prime(&self) -> anyhow::Result<()> {
        let generation = registry_generation::current(&self.pool).await?;
        *self.seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(generation);
        Ok(())
    }

    /// The last generation fully applied.
    pub fn seen(&self) -> Option<i64> {
        *self.seen.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Wakes the loop before its period elapses (R6 calls it from the `kc_registry` listener).
    pub fn poke(&self) {
        self.wake.notify_one();
    }

    /// One pass. The generation is read FIRST and stored only after every cache was refreshed, so a write landing mid-pass is
    /// applied by the next one, and a failed pass leaves `seen` alone so the change is applied when the database returns.
    pub async fn tick(&self) -> anyhow::Result<TickOutcome> {
        let generation = registry_generation::current(&self.pool).await?;
        let outcome = if self.seen() == Some(generation) {
            TickOutcome::Unchanged
        } else {
            self.targets.health.sync_deleted().await?;
            self.targets.listings.clear();
            let flags = kubeclaw_store::registry::load_acks_flags(&self.pool).await?;
            self.targets.channels.replace_acks_flags(flags);
            *self.seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(generation);
            TickOutcome::Applied(generation)
        };
        // After the apply, so a failing health read never delays the listing and acks invalidation; its error is still reported
        // (and retried by the next pass, since it does not depend on `seen`).
        if !self.gate.is_leader() {
            #[cfg(test)]
            if self.fail_reload.load(std::sync::atomic::Ordering::Relaxed) {
                anyhow::bail!("injected health reload failure");
            }
            self.targets.health.reload().await?;
        }
        Ok(outcome)
    }

    /// Starts the supervised `registry_sync` loop: a pass now, then one every period or poke, until `shutdown`.
    pub fn spawn(self: &Arc<Self>, shutdown: Shutdown) {
        let this = self.clone();
        crate::supervise::spawn_loop("registry_sync", move |handle| async move {
            let mut stop = Box::pin(shutdown.wait());
            let mut episode = crate::supervise::FailureEpisode::default();
            loop {
                match this.tick().await {
                    Ok(_) => {
                        if episode.observe(false) == crate::supervise::Transition::Recovered {
                            tracing::info!("registry sync recovered");
                        }
                        handle.pass(PassResult::Ok);
                    }
                    Err(e) => {
                        handle.pass(PassResult::Failed);
                        // ERROR once, when the failure episode starts; repeats during an outage are WARN.
                        if episode.observe(true) == crate::supervise::Transition::Failed {
                            tracing::error!(error = %e, "registry sync failed; this replica may serve stale registry caches until it recovers");
                        } else {
                            tracing::warn!(error = %e, "registry sync still failing; keeping the current caches");
                        }
                    }
                }
                tokio::select! {
                    _ = &mut stop => {
                        handle.finish();
                        break;
                    }
                    _ = tokio::time::sleep(this.period) => {}
                    _ = this.wake.notified() => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::registry::{self, CapabilityManifest};
    use std::time::Instant;

    fn manifest(name: &str, endpoint: &str) -> CapabilityManifest {
        CapabilityManifest {
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            name: name.to_string(),
            image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
            endpoint: endpoint.to_string(),
            credentials: vec![],
            user_credentials: Vec::new(),
            hooks: vec![],
            hook_config: Default::default(),
            uses: Default::default(),
            identity_claims: None,
            workload: None,
        }
    }

    struct World {
        pool: PgPool,
        targets: SyncTargets,
        _guard: kubeclaw_test_support::Guard,
    }

    async fn world() -> World {
        let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
        let targets = SyncTargets {
            health: Arc::new(CapabilityHealth::new(pool.clone())),
            listings: Arc::new(ListingCache::default()),
            channels: Arc::new(ConnectionRegistry::new()),
        };
        World {
            pool,
            targets,
            _guard,
        }
    }

    async fn seed(pool: &PgPool, name: &str) {
        registry::put_capability(
            pool,
            &manifest(
                name,
                &format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
            ),
        )
        .await
        .unwrap();
    }

    fn row(name: &str, status: &str, seq: i64) -> kubeclaw_store::capability_health::HealthRow {
        kubeclaw_store::capability_health::HealthRow {
            name: name.into(),
            status: status.into(),
            consecutive_failures: 3,
            last_ok_at: None,
            last_checked_at: Some(chrono::Utc::now()),
            last_error: Some("connect_refused".into()),
            seq,
            writer: None,
            updated_at: chrono::Utc::now(),
        }
    }

    async fn until(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < end, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn tick_with_an_unchanged_generation_clears_nothing_but_still_reloads_health() {
        let w = world().await;
        seed(&w.pool, "docs").await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        assert!(matches!(
            sync.tick().await.unwrap(),
            TickOutcome::Applied(_)
        ));
        w.targets.listings.seed("docs", 1).await;
        kubeclaw_store::capability_health::upsert(&w.pool, &row("docs", "unreachable", 5))
            .await
            .unwrap();
        assert_eq!(sync.tick().await.unwrap(), TickOutcome::Unchanged);
        assert_eq!(
            w.targets.listings.held(),
            1,
            "the listing cache is untouched"
        );
        assert!(
            w.targets.health.is_unreachable("docs"),
            "health was reloaded from its row"
        );
    }

    #[tokio::test]
    async fn a_leader_tick_does_not_reload_health() {
        let w = world().await;
        seed(&w.pool, "docs").await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::always());
        sync.tick().await.unwrap();
        // The row is written behind the leader's back; the leader's memory is the truth.
        kubeclaw_store::capability_health::upsert(&w.pool, &row("docs", "unreachable", 5))
            .await
            .unwrap();
        assert_eq!(sync.tick().await.unwrap(), TickOutcome::Unchanged);
        assert!(
            !w.targets.health.is_unreachable("docs"),
            "a leader tick must not overwrite its entry"
        );
        // Positive control: a follower tick does.
        let follower = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        follower.tick().await.unwrap();
        assert!(w.targets.health.is_unreachable("docs"));
    }

    #[tokio::test]
    async fn tick_on_a_new_generation_clears_the_listing_cache_and_replaces_acks_flags() {
        let w = world().await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        sync.prime().await.unwrap();
        w.targets.listings.seed("docs", 1).await;
        w.targets.channels.set_instance_acks("ghost", true);
        seed(&w.pool, "docs").await; // bumps
        let TickOutcome::Applied(g) = sync.tick().await.unwrap() else {
            panic!("expected Applied")
        };
        assert_eq!(sync.seen(), Some(g));
        assert_eq!(w.targets.listings.held(), 0);
        assert!(
            !w.targets.channels.instance_acks("ghost"),
            "an instance with no row is dropped from the flags"
        );
    }

    #[tokio::test]
    async fn seen_is_not_advanced_when_a_reload_fails() {
        let w = world().await;
        // A pool whose statements time out, and a lock that makes the generation read wait: the pass fails, then recovers.
        let impatient = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|c, _| {
                Box::pin(async move {
                    sqlx::query("SET statement_timeout = 300")
                        .execute(c)
                        .await
                        .map(|_| ())
                })
            })
            .connect_with((*w.pool.connect_options()).clone())
            .await
            .unwrap();
        let sync = RegistrySync::new(impatient, w.targets.clone(), LeaderGate::follower());
        sync.prime().await.unwrap();
        let primed = sync.seen().unwrap();
        seed(&w.pool, "docs").await; // bumps
        let mut blocker = w.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE registry_generation IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await
            .unwrap();
        assert!(sync.tick().await.is_err());
        assert_eq!(
            sync.seen(),
            Some(primed),
            "a failed pass keeps its old seen"
        );
        blocker.rollback().await.unwrap();
        assert!(matches!(sync.tick().await.unwrap(), TickOutcome::Applied(g) if g > primed));
    }

    #[tokio::test]
    async fn a_health_reload_failure_does_not_prevent_the_generation_apply() {
        let w = world().await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        sync.prime().await.unwrap();
        let primed = sync.seen().unwrap();
        w.targets.listings.seed("docs", 1).await;
        seed(&w.pool, "docs").await; // bumps
        sync.fail_reload
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(sync.tick().await.is_err(), "the reload error is reported");
        assert!(sync.seen().is_some_and(|g| g > primed), "seen advanced");
        assert_eq!(
            w.targets.listings.held(),
            0,
            "the listing cache was cleared"
        );
    }

    #[tokio::test]
    async fn a_primed_poller_applies_only_what_landed_after_the_prime() {
        let w = world().await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        sync.prime().await.unwrap();
        let primed = sync.seen().unwrap();
        assert_eq!(
            sync.tick().await.unwrap(),
            TickOutcome::Unchanged,
            "nothing happened since the prime"
        );
        seed(&w.pool, "late").await; // lands between the prime and the first loop pass
        match sync.tick().await.unwrap() {
            TickOutcome::Applied(g) => assert!(g > primed),
            other => panic!("the write was missed: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unprimed_first_tick_applies_unconditionally() {
        let w = world().await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower());
        assert_eq!(sync.seen(), None);
        let current = registry_generation::current(&w.pool).await.unwrap();
        assert_eq!(sync.tick().await.unwrap(), TickOutcome::Applied(current));
        assert_eq!(sync.seen(), Some(current));
        assert_eq!(sync.tick().await.unwrap(), TickOutcome::Unchanged);
    }

    #[tokio::test]
    async fn poke_wakes_a_sleeping_loop_before_the_period() {
        let w = world().await;
        let sync = RegistrySync::new(w.pool.clone(), w.targets.clone(), LeaderGate::follower())
            .with_period(Duration::from_secs(3600));
        let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        sync.spawn(shutdown);
        until("the first pass", || sync.seen().is_some()).await;
        let first = sync.seen().unwrap();
        seed(&w.pool, "docs").await;
        sync.poke();
        until("the poked pass", || sync.seen().is_some_and(|g| g > first)).await;
        trigger.fire();
    }
}

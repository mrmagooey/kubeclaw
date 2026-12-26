//! The listed-tool resolution of `/mcp tools/call` (docs/specs/2026-12-07-v2-tool-execution-hardening.md N1 step 7): the call's tool is
//! resolved against the callee's own listing (the one `tools/list` would show the caller), so its input schema can be checked before any
//! quota is spent. A listing costs a dial, so unpinned tools read it through a short, bounded, single-flight cache; a PINNED tool always
//! lists fresh (a pin binds what the server says now).
use super::error::Reason;
use super::GatewayState;
use crate::capability::health::{Observation, Source};
use crate::capability::mcp::LIST_TOOLS_DEADLINE;
use crate::capability::tool_policy::admit_capability_tools;
use crate::capability::ErrorClass;
use crate::capability::{ListReport, McpTool};
use crate::turn::tools::ToolArgsCheck;
use kubeclaw_broker::DelegationClaims;
use kubeclaw_store::{registry, PrincipalId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a FAILED listing (an error or a timeout) is remembered, so a burst against a dead callee does not re-dial once per caller.
pub(crate) const LISTING_FAILURE_TTL: Duration = Duration::from_secs(2);
/// How long a caller waits for another caller's listing of the same key before giving up as unverified.
pub(crate) const LISTING_LOCK_WAIT: Duration = LIST_TOOLS_DEADLINE;
/// How long a listing is reused.
pub(crate) const LISTING_TTL: Duration = Duration::from_secs(10);
/// The most listings held at once; the oldest is evicted past it.
pub(crate) const LISTING_MAX_ENTRIES: usize = 1024;

/// (capability, principal, epoch). The epoch changes on registration (a new or changed manifest, the endpoint included), NOT on a health
/// transition, so a listing is reused across health transitions within `LISTING_TTL`. The principal is part of the key because the listing
/// is taken with that principal's identity. A listing identity carries no channel or conversation (D6), so the key is complete: a
/// callee's `tools/list` must not depend on either.
pub(crate) type ListingKey = (String, PrincipalId, u64);

/// What a cell remembers: a listing, or (briefly) that listing failed.
enum Slot {
    Listed(Instant, Arc<Listing>),
    Failed(Instant),
}

type Cell = tokio::sync::Mutex<Option<Slot>>;

/// One callee listing plus the compiled output schemas of its tools: a schema compiles once per listing (so once per cache entry,
/// not once per call). Compiled validators are retained per tool for the cache lifetime of the listing. The map holds at most one entry per listed tool name.
pub(crate) struct Listing {
    pub(crate) report: ListReport,
    output_checks: Mutex<HashMap<String, Arc<ToolArgsCheck>>>,
}

impl Listing {
    pub(crate) fn new(report: ListReport) -> Self {
        Listing {
            report,
            output_checks: Mutex::default(),
        }
    }

    /// The lazy output-schema compile cell of the listed tool `raw`.
    fn output_check(&self, raw: &str) -> Arc<ToolArgsCheck> {
        let mut checks = self.output_checks.lock().unwrap_or_else(|p| p.into_inner());
        checks.entry(raw.to_string()).or_default().clone()
    }
}

/// A resolved tool and the compile cell of its `outputSchema` (shared by every call served from the same cached listing).
pub(crate) struct ListedTool {
    pub(crate) tool: McpTool,
    pub(crate) output_check: Arc<ToolArgsCheck>,
}

#[derive(Default)]
struct Cells {
    next_seq: u64,
    map: HashMap<ListingKey, (u64, Arc<Cell>)>,
}

impl std::fmt::Debug for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listing")
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ListedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListedTool")
            .field("tool", &self.tool.name)
            .finish_non_exhaustive()
    }
}

/// Single-flight, TTL-bounded, size-bounded cache of capability listings.
pub struct ListingCache {
    ttl: Duration,
    failure_ttl: Duration,
    lock_wait: Duration,
    max: usize,
    cells: Mutex<Cells>,
}

impl Default for ListingCache {
    fn default() -> Self {
        Self::with_limits(LISTING_TTL, LISTING_MAX_ENTRIES)
    }
}

impl ListingCache {
    pub(crate) fn with_limits(ttl: Duration, max: usize) -> Self {
        ListingCache {
            ttl,
            failure_ttl: LISTING_FAILURE_TTL,
            lock_wait: LISTING_LOCK_WAIT,
            max,
            cells: Mutex::new(Cells::default()),
        }
    }

    /// The cell of `key`. When absent it is created, after every expired cell is swept (a cell locked because it is in use is kept) and
    /// the oldest evicted past the size bound. An idle cache keeps its expired entries until the next miss (at most `max`).
    fn cell(&self, key: &ListingKey) -> Arc<Cell> {
        let mut cells = self.cells.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, cell)) = cells.map.get(key) {
            return cell.clone();
        }
        cells.map.retain(|_, (_, cell)| match cell.try_lock() {
            Ok(slot) => match slot.as_ref() {
                Some(Slot::Listed(at, _)) => at.elapsed() < self.ttl,
                Some(Slot::Failed(at)) => at.elapsed() < self.failure_ttl,
                None => true,
            },
            Err(_) => true,
        });
        while cells.map.len() >= self.max.max(1) {
            let Some(oldest) = cells
                .map
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cells.map.remove(&oldest);
        }
        let seq = cells.next_seq;
        cells.next_seq += 1;
        let cell = Arc::new(Cell::default());
        cells.map.insert(key.clone(), (seq, cell.clone()));
        cell
    }

    #[cfg(test)]
    fn with_waits(mut self, failure_ttl: Duration, lock_wait: Duration) -> Self {
        self.failure_ttl = failure_ttl;
        self.lock_wait = lock_wait;
        self
    }

    /// The fresh listing of `key`, or the result of `list` (run by ONE caller; concurrent misses wait for it, at most `lock_wait`). A
    /// FAILED listing is remembered for `failure_ttl`: callers in that window get `unavailable` at once instead of re-dialling, and so
    /// does a caller that waited out `lock_wait`. A caller dropped mid-listing releases the key to the next waiter.
    pub(crate) async fn get_or_list<E, F, Fut>(
        &self,
        key: ListingKey,
        unavailable: E,
        list: F,
    ) -> Result<Arc<Listing>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ListReport, E>>,
    {
        let cell = self.cell(&key);
        let Ok(mut slot) = tokio::time::timeout(self.lock_wait, cell.lock()).await else {
            return Err(unavailable);
        };
        match slot.as_ref() {
            Some(Slot::Listed(at, report)) if at.elapsed() < self.ttl => return Ok(report.clone()),
            Some(Slot::Failed(at)) if at.elapsed() < self.failure_ttl => return Err(unavailable),
            _ => {}
        }
        match list().await {
            Ok(report) => {
                let report = Arc::new(Listing::new(report));
                *slot = Some(Slot::Listed(Instant::now(), report.clone()));
                Ok(report)
            }
            Err(e) => {
                *slot = Some(Slot::Failed(Instant::now()));
                Err(e)
            }
        }
    }

    /// Drops every cached listing (the registry generation moved: a manifest, endpoint or capability changed on some replica). A
    /// listing in flight finishes into a cell no later call can find, so its result is used once and then forgotten.
    pub fn clear(&self) {
        self.cells
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map
            .clear();
    }

    /// How many cells are held (tests).
    #[doc(hidden)]
    pub fn held(&self) -> usize {
        self.cells
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map
            .len()
    }

    /// Caches an empty complete listing of `capability` at `epoch` (tests).
    #[doc(hidden)]
    pub async fn seed(&self, capability: &str, epoch: u64) {
        let key: ListingKey = (
            capability.to_string(),
            PrincipalId(uuid::Uuid::nil()),
            epoch,
        );
        let _ = self
            .get_or_list(key, (), || async {
                Ok::<_, ()>(ListReport {
                    tools: Vec::new(),
                    complete: true,
                })
            })
            .await;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.cells.lock().unwrap().map.len()
    }
}

/// Why a call's tool could not be resolved. `Unknown`: the callee's complete listing lacks it. `Unverified`: the listing failed, timed
/// out or was cut short. `PinUnverified`: the tool is pinned and the fresh listing does not show it as pinned. `Internal`: a token mint
/// failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveFailure {
    Unknown,
    Unverified,
    PinUnverified,
    Internal,
}

/// One listing of `capability` for `claims`' principal, bounded by `LIST_TOOLS_DEADLINE`; the result feeds the capability's health.
pub(crate) async fn list_once(
    state: &GatewayState,
    claims: &DelegationClaims,
    capability: &str,
    cap: &registry::CapabilityManifest,
) -> Result<ListReport, ResolveFailure> {
    let target = state.capabilities.target_for(&cap.endpoint, cap.upstream.as_ref()).map_err(|e| {
        tracing::warn!(error = ?e, capability = ?capability, "gateway listing: the transport could not be resolved");
        ResolveFailure::Unverified
    })?;
    // An upstream callee is sent no identity token (as in `tools/list`).
    let identity = if target.is_broker() {
        String::new()
    } else {
        super::mcp::identity_for(state, claims, capability)
            .map_err(|_: Reason| ResolveFailure::Internal)?
    };
    let epoch = state.health.epoch(capability);
    match tokio::time::timeout(
        LIST_TOOLS_DEADLINE,
        state.capabilities.list_tools_report_at(&target, &identity),
    )
    .await
    {
        Ok(result) => {
            state
                .health
                .record_outcome(capability, epoch, Source::Listing, &result);
            result.map_err(|e| {
                tracing::warn!(error = ?e, capability = ?capability, "gateway listing: the listing failed");
                ResolveFailure::Unverified
            })
        }
        Err(_) => {
            tracing::warn!(capability = ?capability, "gateway listing: the listing timed out");
            state.health.record(
                capability,
                epoch,
                Observation::Failure(ErrorClass::Timeout, None),
            );
            Err(ResolveFailure::Unverified)
        }
    }
}

/// The listing of `capability` for `principal` through the shared cache (key: capability, principal, epoch; single-flight; 2 s failure
/// memo), counted as `kubeclaw_gateway_listing_total{result}`. A cache hit records no health observation; the dial that fills the cache does.
pub(crate) async fn cached_listing(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    capability: &str,
    cap: &registry::CapabilityManifest,
) -> Result<Arc<Listing>, ResolveFailure> {
    let key = (
        capability.to_string(),
        principal,
        state.health.epoch(capability),
    );
    let dialled = std::sync::atomic::AtomicBool::new(false);
    let result = state
        .listing_cache
        .get_or_list(key, ResolveFailure::Unverified, || {
            dialled.store(true, std::sync::atomic::Ordering::SeqCst);
            list_once(state, claims, capability, cap)
        })
        .await;
    super::metrics::record_listing(
        match (&result, dialled.load(std::sync::atomic::Ordering::SeqCst)) {
            (Err(_), _) => "failed",
            (Ok(_), true) => "miss",
            (Ok(_), false) => "hit",
        },
    );
    result
}

/// N1 step 7: the tool `raw` of `capability`, as the callee's listing shows it under the capability's own policy. A pinned tool bypasses
/// the cache.
pub(crate) async fn resolve_listed_tool(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    capability: &str,
    cap: &registry::CapabilityManifest,
    raw: &str,
) -> Result<ListedTool, ResolveFailure> {
    let pinned = cap.tools.as_ref().is_some_and(|p| p.pins.contains_key(raw));
    let report = if pinned {
        Arc::new(Listing::new(
            list_once(state, claims, capability, cap)
                .await
                .map_err(|f| match f {
                    ResolveFailure::Internal => f,
                    _ => ResolveFailure::PinUnverified,
                })?,
        ))
    } else {
        cached_listing(state, claims, principal, capability, cap).await?
    };
    let complete = report.report.complete;
    // The whole listing goes through the admission rule: it drops duplicate and invalid names across the list, so the one tool cannot be
    // judged alone.
    let admitted =
        admit_capability_tools(capability, cap.tools.as_ref(), report.report.tools.clone());
    match admitted.kept.into_iter().find(|(_, t)| t.name == raw) {
        Some((_, tool)) => Ok(ListedTool {
            output_check: report.output_check(raw),
            tool,
        }),
        None if pinned => Err(ResolveFailure::PinUnverified),
        None if complete => Err(ResolveFailure::Unknown),
        None => Err(ResolveFailure::Unverified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::fake::FakeCapability;
    use crate::capability::tool_policy::tool_digest;
    use kubeclaw_broker::{DelegationMode, KeyRing};
    use kubeclaw_store::registry::ToolPolicy;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.into(),
            description: format!("{name} tool"),
            input_schema: serde_json::json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }
    }
    fn report() -> ListReport {
        ListReport {
            tools: vec![tool("send")],
            complete: true,
        }
    }
    fn key(cap: &str, principal: u128, epoch: u64) -> ListingKey {
        (
            cap.into(),
            PrincipalId(uuid::Uuid::from_u128(principal)),
            epoch,
        )
    }
    async fn count_list(cache: &ListingCache, k: ListingKey, n: &AtomicUsize) {
        cache
            .get_or_list(k, (), || async {
                n.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(report())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cache_hits_within_ttl_and_misses_after() {
        let cache = ListingCache::with_limits(Duration::from_millis(150), 8);
        let n = AtomicUsize::new(0);
        count_list(&cache, key("mail", 1, 0), &n).await;
        count_list(&cache, key("mail", 1, 0), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 1, "the second read is a hit");
        tokio::time::sleep(Duration::from_millis(250)).await;
        count_list(&cache, key("mail", 1, 0), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 2, "past the TTL it lists again");
    }

    #[tokio::test]
    async fn cache_key_includes_principal_and_health_epoch() {
        let cache = ListingCache::default();
        let n = AtomicUsize::new(0);
        for k in [
            key("mail", 1, 0),
            key("mail", 2, 0),
            key("mail", 1, 1),
            key("other", 1, 0),
        ] {
            count_list(&cache, k, &n).await;
        }
        assert_eq!(
            n.load(Ordering::SeqCst),
            4,
            "a different principal, epoch or capability is a different listing"
        );
        count_list(&cache, key("mail", 1, 1), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 4, "control: the same key hits");
    }

    async fn failing_list(
        cache: &ListingCache,
        n: &AtomicUsize,
        take: Duration,
    ) -> Result<Arc<Listing>, &'static str> {
        cache
            .get_or_list(key("mail", 1, 0), "unavailable", || async {
                n.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(take).await;
                Err::<ListReport, _>("down")
            })
            .await
    }

    #[tokio::test]
    async fn a_failure_is_served_from_the_negative_cache_and_re_dialled_after_it() {
        let cache =
            ListingCache::default().with_waits(Duration::from_millis(200), Duration::from_secs(4));
        let n = AtomicUsize::new(0);
        assert_eq!(
            failing_list(&cache, &n, Duration::ZERO).await.unwrap_err(),
            "down"
        );
        assert_eq!(
            failing_list(&cache, &n, Duration::ZERO).await.unwrap_err(),
            "unavailable"
        );
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "the second caller did not dial"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            failing_list(&cache, &n, Duration::ZERO).await.unwrap_err(),
            "down"
        );
        assert_eq!(
            n.load(Ordering::SeqCst),
            2,
            "after the failure TTL it dials again"
        );
        // a failure of one key never poisons another
        let ok = AtomicUsize::new(0);
        count_list(&cache, key("other", 1, 0), &ok).await;
        assert_eq!(ok.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_concurrent_burst_against_a_failing_callee_dials_once_and_finishes_at_once() {
        let cache =
            ListingCache::default().with_waits(Duration::from_secs(2), Duration::from_secs(4));
        let n = AtomicUsize::new(0);
        let started = Instant::now();
        let results = futures::future::join_all(
            (0..30).map(|_| failing_list(&cache, &n, Duration::from_millis(300))),
        )
        .await;
        assert!(results.iter().all(|r| r.is_err()));
        assert_eq!(n.load(Ordering::SeqCst), 1, "30 callers, one dial");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_waiter_gives_up_after_the_lock_wait() {
        let cache =
            ListingCache::default().with_waits(Duration::from_secs(2), Duration::from_millis(80));
        let slow = cache.get_or_list(key("mail", 1, 0), "unavailable", || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok::<_, &str>(report())
        });
        let started = Instant::now();
        let waiter = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cache
                .get_or_list(key("mail", 1, 0), "unavailable", || async {
                    Ok::<_, &str>(report())
                })
                .await
        };
        let (leader, waited) = tokio::join!(slow, waiter);
        assert!(leader.is_ok());
        assert_eq!(waited.unwrap_err(), "unavailable");
        assert!(started.elapsed() < Duration::from_millis(600));
    }

    #[tokio::test]
    async fn a_cancelled_leader_releases_its_waiters() {
        let cache = ListingCache::default();
        let n = AtomicUsize::new(0);
        let leader = cache.get_or_list(key("mail", 1, 0), (), || async {
            std::future::pending::<()>().await;
            Ok::<_, ()>(report())
        });
        let waiter = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            count_list(&cache, key("mail", 1, 0), &n).await;
        };
        // the leader is dropped mid-listing when the timeout fires; the waiter queued behind it then lists itself
        let (_, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(100), leader),
            waiter
        );
        assert_eq!(n.load(Ordering::SeqCst), 1, "the waiter became the leader");
    }

    #[tokio::test]
    async fn single_flight_lists_once_for_concurrent_misses() {
        let cache = ListingCache::default();
        let n = AtomicUsize::new(0);
        let one = || async {
            cache
                .get_or_list(key("mail", 1, 0), (), || async {
                    n.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok::<_, ()>(report())
                })
                .await
                .unwrap()
        };
        futures::future::join_all((0..8).map(|_| one())).await;
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "eight concurrent misses list once"
        );
    }

    #[tokio::test]
    async fn cache_is_bounded() {
        let cache = ListingCache::with_limits(Duration::from_secs(60), 3);
        let n = AtomicUsize::new(0);
        for i in 0..10 {
            count_list(&cache, key("mail", i, 0), &n).await;
        }
        assert_eq!(cache.len(), 3, "never more than the bound");
        assert_eq!(n.load(Ordering::SeqCst), 10);
        count_list(&cache, key("mail", 9, 0), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 10, "the newest entry survived");
        count_list(&cache, key("mail", 0, 0), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 11, "the oldest was evicted");
    }

    #[tokio::test]
    async fn creating_a_cell_sweeps_expired_entries_and_keeps_live_ones() {
        let cache = ListingCache::with_limits(Duration::from_millis(100), 64);
        let n = AtomicUsize::new(0);
        for i in 0..5 {
            count_list(&cache, key("mail", i, 0), &n).await;
        }
        assert_eq!(cache.len(), 5);
        tokio::time::sleep(Duration::from_millis(200)).await;
        count_list(&cache, key("mail", 100, 0), &n).await;
        assert_eq!(
            cache.len(),
            1,
            "the five expired entries were swept; only the new one is held"
        );
        // control: an unexpired entry survives the next creation
        count_list(&cache, key("mail", 101, 0), &n).await;
        assert_eq!(cache.len(), 2, "a live entry is not swept");
    }

    #[tokio::test]
    async fn the_sweep_sweeps_an_expired_failure_and_keeps_a_locked_cell() {
        let cache = ListingCache::with_limits(Duration::from_millis(50), 64)
            .with_waits(Duration::from_millis(50), Duration::from_secs(4));
        let n = AtomicUsize::new(0);
        count_list(&cache, key("mail", 1, 0), &n).await;
        let _ = cache
            .get_or_list(key("mail", 2, 0), (), || async {
                Err::<ListReport, ()>(())
            })
            .await;
        // a cell in use: its leader is mid-listing (the cell lock is held)
        let busy = cache.get_or_list(key("mail", 3, 0), (), || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok::<_, ()>(report())
        });
        let sweeper = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            count_list(&cache, key("mail", 4, 0), &n).await;
            cache.len()
        };
        let (_, held) = tokio::join!(busy, sweeper);
        assert_eq!(
            held, 2,
            "the expired listed and failed cells went; the locked cell and the new one stayed"
        );
    }

    #[tokio::test]
    async fn clear_drops_cached_listings_and_the_next_call_relists() {
        let cache = ListingCache::with_limits(Duration::from_secs(60), 8);
        let n = AtomicUsize::new(0);
        count_list(&cache, key("a", 1, 1), &n).await;
        count_list(&cache, key("a", 1, 1), &n).await;
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "the second call is served from the cache"
        );
        cache.clear();
        assert_eq!(cache.len(), 0);
        count_list(&cache, key("a", 1, 1), &n).await;
        assert_eq!(
            n.load(Ordering::SeqCst),
            2,
            "after clear the listing is taken again"
        );
    }

    #[tokio::test]
    async fn the_size_bound_still_holds_with_the_sweep() {
        let cache = ListingCache::with_limits(Duration::from_secs(60), 3);
        let n = AtomicUsize::new(0);
        for i in 0..10 {
            count_list(&cache, key("mail", i, 0), &n).await;
            assert!(cache.len() <= 3);
        }
        assert_eq!(cache.len(), 3);
    }

    fn state_with(fake: Arc<FakeCapability>) -> GatewayState {
        let pool = sqlx::PgPool::connect_lazy("postgres://x:x@127.0.0.1:1/x").unwrap();
        GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(KeyRing::generate("k1")),
            Arc::new(crate::turn::live::LiveTurns::default()),
            super::super::GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://b",
        )
        .unwrap()
        .with_capabilities(fake)
    }
    fn claims() -> DelegationClaims {
        DelegationClaims {
            tree: None,
            cid: None,
            agent_run: None,
            guard_hops: None,
            sub: uuid::Uuid::new_v4().to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }
    fn manifest(policy: Option<ToolPolicy>) -> registry::CapabilityManifest {
        serde_json::from_value(serde_json::json!({
            "name": "mail", "image": "i", "endpoint": "http://mail:8080/mcp",
            "tools": policy,
        }))
        .unwrap()
    }
    fn lists(fake: &FakeCapability) -> usize {
        fake.calls().iter().filter(|c| c.2.is_empty()).count()
    }

    #[tokio::test]
    async fn pinned_tool_bypasses_the_cache() {
        let fake = Arc::new(FakeCapability::new(
            vec![tool("send"), tool("list")],
            Default::default(),
        ));
        let state = state_with(fake.clone());
        let p = PrincipalId(uuid::Uuid::new_v4());
        let pinned = ToolPolicy {
            pins: [("send".to_string(), tool_digest(&tool("send")))].into(),
            ..Default::default()
        };
        let cap = manifest(Some(pinned));
        for _ in 0..2 {
            let t = resolve_listed_tool(&state, &claims(), p, "mail", &cap, "send")
                .await
                .unwrap();
            assert_eq!(t.tool.name, "send");
        }
        assert_eq!(lists(&fake), 2, "a pinned tool lists fresh every time");
        for _ in 0..2 {
            resolve_listed_tool(&state, &claims(), p, "mail", &cap, "list")
                .await
                .unwrap();
        }
        assert_eq!(
            lists(&fake),
            3,
            "control: the unpinned tool lists once and then hits the cache"
        );
    }

    #[tokio::test]
    async fn a_cached_listing_shares_one_output_check_per_tool() {
        let fake = Arc::new(FakeCapability::new(
            vec![tool("send"), tool("list")],
            Default::default(),
        ));
        let state = state_with(fake.clone());
        let p = PrincipalId(uuid::Uuid::new_v4());
        let cap = manifest(None);
        let first = resolve_listed_tool(&state, &claims(), p, "mail", &cap, "send")
            .await
            .unwrap();
        let second = resolve_listed_tool(&state, &claims(), p, "mail", &cap, "send")
            .await
            .unwrap();
        let other = resolve_listed_tool(&state, &claims(), p, "mail", &cap, "list")
            .await
            .unwrap();
        assert_eq!(lists(&fake), 1, "one listing served all three");
        assert!(
            Arc::ptr_eq(&first.output_check, &second.output_check),
            "the output schema compiles once per cache entry"
        );
        assert!(
            !Arc::ptr_eq(&first.output_check, &other.output_check),
            "each tool has its own cell"
        );
    }

    #[tokio::test]
    async fn a_missing_tool_is_unknown_on_a_complete_listing_and_a_failed_listing_is_unverified() {
        let fake = Arc::new(FakeCapability::new(vec![tool("send")], Default::default()));
        let state = state_with(fake.clone());
        let p = PrincipalId(uuid::Uuid::new_v4());
        let cap = manifest(None);
        assert_eq!(
            resolve_listed_tool(&state, &claims(), p, "mail", &cap, "ghost")
                .await
                .unwrap_err(),
            ResolveFailure::Unknown
        );
        let down = Arc::new(FakeCapability::unreachable());
        let state = state_with(down);
        assert_eq!(
            resolve_listed_tool(&state, &claims(), p, "mail", &cap, "send")
                .await
                .unwrap_err(),
            ResolveFailure::Unverified
        );
        let pinned = ToolPolicy {
            pins: [("send".to_string(), "0".repeat(64))].into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_listed_tool(
                &state,
                &claims(),
                p,
                "mail",
                &manifest(Some(pinned)),
                "send"
            )
            .await
            .unwrap_err(),
            ResolveFailure::PinUnverified
        );
    }
}

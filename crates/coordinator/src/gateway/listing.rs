//! The listed-tool resolution of `/mcp tools/call` (docs/specs/2026-12-07-v2-tool-execution-hardening.md N1 step 9): the call's tool is
//! resolved against the callee's own listing (the one `tools/list` would show the caller), so its input schema can be checked before any
//! quota is spent. A listing costs a dial, so unpinned tools read it through a short, bounded, single-flight cache; a PINNED tool always
//! lists fresh (a pin binds what the server says now).
use super::error::Reason;
use super::GatewayState;
use crate::capability::health::Source;
use crate::capability::mcp::LIST_TOOLS_DEADLINE;
use crate::capability::tool_policy::admit_capability_tools;
use crate::capability::{ListReport, McpTool};
use kubeclaw_broker::DelegationClaims;
use kubeclaw_store::{registry, PrincipalId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a listing is reused.
pub(crate) const LISTING_TTL: Duration = Duration::from_secs(10);
/// The most listings held at once; the oldest is evicted past it.
pub(crate) const LISTING_MAX_ENTRIES: usize = 1024;

/// (capability, principal, health epoch). The principal is part of the key because the listing is taken with that principal's
/// identity; the epoch, so a health transition never serves a listing taken before it.
pub(crate) type ListingKey = (String, PrincipalId, u64);

type Cell = tokio::sync::Mutex<Option<(Instant, Arc<ListReport>)>>;

#[derive(Default)]
struct Cells {
    next_seq: u64,
    map: HashMap<ListingKey, (u64, Arc<Cell>)>,
}

/// Single-flight, TTL-bounded, size-bounded cache of capability listings.
pub(crate) struct ListingCache {
    ttl: Duration,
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
            max,
            cells: Mutex::new(Cells::default()),
        }
    }

    /// The cell of `key`, created (evicting the oldest cell past the bound) when absent.
    fn cell(&self, key: &ListingKey) -> Arc<Cell> {
        let mut cells = self.cells.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, cell)) = cells.map.get(key) {
            return cell.clone();
        }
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

    /// The fresh listing of `key`, or the result of `list` (run by ONE caller; concurrent misses wait for it). A failed listing is not
    /// cached.
    pub(crate) async fn get_or_list<E, F, Fut>(
        &self,
        key: ListingKey,
        list: F,
    ) -> Result<Arc<ListReport>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ListReport, E>>,
    {
        let cell = self.cell(&key);
        let mut slot = cell.lock().await;
        if let Some((at, report)) = slot.as_ref() {
            if at.elapsed() < self.ttl {
                return Ok(report.clone());
            }
        }
        let report = Arc::new(list().await?);
        *slot = Some((Instant::now(), report.clone()));
        Ok(report)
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
async fn list_once(
    state: &GatewayState,
    claims: &DelegationClaims,
    capability: &str,
    cap: &registry::CapabilityManifest,
) -> Result<ListReport, ResolveFailure> {
    let target = state.capabilities.target_for(&cap.endpoint, cap.upstream.as_ref()).map_err(|e| {
        tracing::warn!(error = ?e, capability = ?capability, "gateway tools/call: the transport could not be resolved for the listing");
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
                tracing::warn!(error = ?e, capability = ?capability, "gateway tools/call: the listing failed");
                ResolveFailure::Unverified
            })
        }
        Err(_) => {
            tracing::warn!(capability = ?capability, "gateway tools/call: the listing timed out");
            Err(ResolveFailure::Unverified)
        }
    }
}

/// N1 step 9: the tool `raw` of `capability`, as the callee's listing shows it under the capability's own policy. A pinned tool bypasses
/// the cache.
pub(crate) async fn resolve_listed_tool(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    capability: &str,
    cap: &registry::CapabilityManifest,
    raw: &str,
) -> Result<McpTool, ResolveFailure> {
    let pinned = cap.tools.as_ref().is_some_and(|p| p.pins.contains_key(raw));
    let report = if pinned {
        Arc::new(
            list_once(state, claims, capability, cap)
                .await
                .map_err(|f| match f {
                    ResolveFailure::Internal => f,
                    _ => ResolveFailure::PinUnverified,
                })?,
        )
    } else {
        let key = (
            capability.to_string(),
            principal,
            state.health.epoch(capability),
        );
        state
            .listing_cache
            .get_or_list(key, || list_once(state, claims, capability, cap))
            .await?
    };
    let complete = report.complete;
    let admitted = admit_capability_tools(capability, cap.tools.as_ref(), report.tools.clone());
    match admitted.kept.into_iter().find(|(_, t)| t.name == raw) {
        Some((_, tool)) => Ok(tool),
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
            .get_or_list(k, || async {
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

    #[tokio::test]
    async fn a_failed_listing_is_not_cached() {
        let cache = ListingCache::default();
        let n = AtomicUsize::new(0);
        let failed = cache
            .get_or_list(key("mail", 1, 0), || async { Err::<ListReport, _>("down") })
            .await;
        assert!(failed.is_err());
        count_list(&cache, key("mail", 1, 0), &n).await;
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_flight_lists_once_for_concurrent_misses() {
        let cache = ListingCache::default();
        let n = AtomicUsize::new(0);
        let one = || async {
            cache
                .get_or_list(key("mail", 1, 0), || async {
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
            agent_run: None,
            sub: uuid::Uuid::new_v4().to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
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
            assert_eq!(t.name, "send");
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

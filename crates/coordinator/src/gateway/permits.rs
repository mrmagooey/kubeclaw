//! Gateway permit pools (docs/specs/2026-12-07-v2-tool-execution-hardening.md C4-1, C4-2). Every acquisition is a try-acquire: nothing
//! ever waits on a permit, and a full pool or per-caller cap is the 429 `concurrency_cap` refusal.
//!
//! Two levels:
//! - the **pre-auth pool** (`PreAuthPermit`) is taken first on every gateway route except `/v1/agent-runs`, held while the body is read and
//!   the token verified, and dropped when the route permit is taken;
//! - the **route pools** (`Pool`), chosen after authentication, each with a per-`via` sub-cap (`RoutePermit`). A route permit is held for
//!   the rest of the request (for an SSE response inside the stream guard). The broker's own two routes (the Job registry read and the
//!   egress report) verify a token that needs no lookup first and take their pool directly (`BrokerJobs`, `Egress`), never the pre-auth
//!   pool, so a flood without a valid token holds no slot.
//!
//! The per-`via` counter (`ViaCounter`) is the one `POST /v1/agent-runs` also uses for its per-capability cap.
use super::error::Reason;
use super::metrics::{InFlight, InFlightGuard};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The route pools. `McpNested` is the pool of `/mcp` calls whose delegation depth is 2 or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    Llm,
    Mcp,
    McpNested,
    Other,
    Egress,
    /// `GET /v1/broker/jobs/:jid`, the tool broker's own Job registry reads: kept apart so a flood on any workload route cannot
    /// starve the broker's liveness checks.
    BrokerJobs,
}

impl Pool {
    pub const ALL: [Pool; 6] = [
        Pool::Llm,
        Pool::Mcp,
        Pool::McpNested,
        Pool::Other,
        Pool::Egress,
        Pool::BrokerJobs,
    ];

    /// The `pool` label of `kubeclaw_gateway_in_flight` and the env suffix (upper-cased).
    pub fn label(self) -> &'static str {
        match self {
            Pool::Llm => "llm",
            Pool::Mcp => "mcp",
            Pool::McpNested => "mcp_nested",
            Pool::Other => "other",
            Pool::Egress => "egress",
            Pool::BrokerJobs => "broker_jobs",
        }
    }

    /// The pool a request of `pool` is taken from at delegation `depth`: `/mcp` calls of depth 2 or more use the nested pool.
    pub fn at_depth(self, depth: u8) -> Pool {
        if self == Pool::Mcp && depth >= 2 {
            Pool::McpNested
        } else {
            self
        }
    }

    /// The position of the pool in `Pool::ALL`.
    fn index(self) -> usize {
        match self {
            Pool::Llm => 0,
            Pool::Mcp => 1,
            Pool::McpNested => 2,
            Pool::Other => 3,
            Pool::Egress => 4,
            Pool::BrokerJobs => 5,
        }
    }

    fn env_suffix(self) -> &'static str {
        match self {
            Pool::Llm => "LLM",
            Pool::Mcp => "MCP",
            Pool::McpNested => "MCP_NESTED",
            Pool::Other => "OTHER",
            Pool::Egress => "EGRESS",
            Pool::BrokerJobs => "BROKER_JOBS",
        }
    }
}

/// The pre-auth pool default and ceiling.
pub const DEFAULT_MAX_PRE_AUTH: usize = 64;
pub const MAX_PRE_AUTH_ENV: &str = "KUBECLAW_GATEWAY_MAX_PRE_AUTH";
/// The upper bound of every pool and cap setting.
pub const POOL_SETTING_MAX: usize = 1024;

/// One route pool: its size and its per-`via` sub-cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLimits {
    pub total: usize,
    pub per_caller: usize,
}

/// The route pools' settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    pub llm: PoolLimits,
    pub mcp: PoolLimits,
    pub mcp_nested: PoolLimits,
    pub other: PoolLimits,
    pub egress: PoolLimits,
    /// The broker's Job registry reads (`GET /v1/broker/jobs/:jid`).
    pub broker_jobs: PoolLimits,
    /// Open long-polls of `GET /v1/agent-runs/:id?wait=`: `total` in the gateway, `per_caller` for one capability.
    pub run_waiters: PoolLimits,
}

impl Default for PoolConfig {
    fn default() -> Self {
        let l = |total, per_caller| PoolLimits { total, per_caller };
        PoolConfig {
            llm: l(48, 16),
            mcp: l(32, 8),
            mcp_nested: l(16, 8),
            other: l(16, 8),
            egress: l(8, 8),
            broker_jobs: l(32, 32),
            run_waiters: l(MAX_RUN_WAITERS, MAX_RUN_WAITERS_PER_CAPABILITY),
        }
    }
}

impl PoolConfig {
    /// Test hook: every pool and per-caller cap set to `n`.
    #[doc(hidden)]
    pub fn uniform(n: usize) -> Self {
        let l = PoolLimits {
            total: n,
            per_caller: n,
        };
        PoolConfig {
            llm: l,
            mcp: l,
            mcp_nested: l,
            other: l,
            egress: l,
            broker_jobs: l,
            run_waiters: l,
        }
    }

    pub fn limits(&self, pool: Pool) -> PoolLimits {
        match pool {
            Pool::Llm => self.llm,
            Pool::Mcp => self.mcp,
            Pool::McpNested => self.mcp_nested,
            Pool::Other => self.other,
            Pool::Egress => self.egress,
            Pool::BrokerJobs => self.broker_jobs,
        }
    }

    fn limits_mut(&mut self, pool: Pool) -> &mut PoolLimits {
        match pool {
            Pool::Llm => &mut self.llm,
            Pool::Mcp => &mut self.mcp,
            Pool::McpNested => &mut self.mcp_nested,
            Pool::Other => &mut self.other,
            Pool::Egress => &mut self.egress,
            Pool::BrokerJobs => &mut self.broker_jobs,
        }
    }

    /// `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_<POOL>` and `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_<POOL>`, each 1..=1024; a per-caller cap above
    /// its pool is an error.
    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let mut cfg = PoolConfig::default();
        for pool in Pool::ALL {
            let sfx = pool.env_suffix();
            let l = cfg.limits_mut(pool);
            l.total = bounded(
                &format!("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_{sfx}"),
                get,
                l.total,
            )?;
            let cap_name = format!("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_{sfx}");
            l.per_caller = bounded(&cap_name, get, l.per_caller)?;
            anyhow::ensure!(
                l.per_caller <= l.total,
                "{cap_name}={} must not exceed KUBECLAW_GATEWAY_MAX_IN_FLIGHT_{sfx}={}",
                l.per_caller,
                l.total
            );
        }
        let w = &mut cfg.run_waiters;
        w.total = bounded(RUN_WAITERS_ENV, get, w.total)?;
        w.per_caller = bounded(RUN_WAITERS_PER_CAPABILITY_ENV, get, w.per_caller)?;
        anyhow::ensure!(
            w.per_caller <= w.total,
            "{RUN_WAITERS_PER_CAPABILITY_ENV}={} must not exceed {RUN_WAITERS_ENV}={}",
            w.per_caller,
            w.total
        );
        Ok(cfg)
    }
}

/// A strict integer setting in `1..=POOL_SETTING_MAX`.
pub(super) fn bounded(
    name: &str,
    get: &impl Fn(&str) -> Option<String>,
    default: usize,
) -> anyhow::Result<usize> {
    let v = super::parse_num(name, get(name), default, 1usize)?;
    anyhow::ensure!(
        v <= POOL_SETTING_MAX,
        "{name} must be at most {POOL_SETTING_MAX}"
    );
    Ok(v)
}

/// A per-key counter with a cap. Try-acquire only.
pub(crate) struct ViaCounter {
    counts: Arc<Mutex<HashMap<Arc<str>, usize>>>,
    cap: usize,
}

/// Releases one per-key count on drop.
pub(crate) struct CapabilityPermit {
    map: Arc<Mutex<HashMap<Arc<str>, usize>>>,
    key: Arc<str>,
}

impl Drop for CapabilityPermit {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = map.get_mut(&*self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.key);
            }
        }
    }
}

impl ViaCounter {
    pub(crate) fn new(cap: usize) -> Self {
        ViaCounter {
            counts: Default::default(),
            cap,
        }
    }

    pub(crate) fn take(&self, key: &str) -> Result<CapabilityPermit, Reason> {
        // A cap of 0 admits nothing and must never leave a zero entry behind.
        if self.cap == 0 {
            return Err(Reason::ConcurrencyCap);
        }
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let key: Arc<str> = if let Some(k) = map.get_key_value(key).map(|(k, _)| k.clone()) {
            let n = map.get_mut(key).expect("the key was just found");
            if *n >= self.cap {
                return Err(Reason::ConcurrencyCap);
            }
            *n += 1;
            k
        } else {
            let k: Arc<str> = Arc::from(key);
            map.insert(k.clone(), 1);
            k
        };
        Ok(CapabilityPermit {
            map: self.counts.clone(),
            key,
        })
    }
}

/// The settings of the two waiter caps (`1..=1024`, digits only; a per-capability cap above the total is a startup error).
pub const RUN_WAITERS_ENV: &str = "KUBECLAW_GATEWAY_MAX_RUN_WAITERS";
pub const RUN_WAITERS_PER_CAPABILITY_ENV: &str = "KUBECLAW_GATEWAY_MAX_RUN_WAITERS_PER_CAPABILITY";
/// Default of long-polls of `GET /v1/agent-runs/:id?wait=` open in the gateway, in total.
pub const MAX_RUN_WAITERS: usize = 32;
/// Default of long-polls open for one capability (`via`).
pub const MAX_RUN_WAITERS_PER_CAPABILITY: usize = 8;

/// The waiter permits of the background-run read route: a total and a per-capability count, try-acquire only. A waiter holds one for
/// its whole wait, apart from (and after) its route-pool permit, so a wait never occupies the `Other` pool.
pub(crate) struct AgentRunWaiters {
    total: Arc<Semaphore>,
    size: usize,
    per_capability: ViaCounter,
}

/// One open long-poll; both counts are released on drop.
pub(crate) struct WaiterPermit {
    _total: OwnedSemaphorePermit,
    _capability: CapabilityPermit,
}

impl AgentRunWaiters {
    pub(crate) fn new(total: usize, per_capability: usize) -> Self {
        AgentRunWaiters {
            total: Arc::new(Semaphore::new(total)),
            size: total,
            per_capability: ViaCounter::new(per_capability),
        }
    }

    /// A permit for one more long-poll of `via`, or [`Reason::ConcurrencyCap`].
    pub(crate) fn take(&self, via: &str) -> Result<WaiterPermit, Reason> {
        let total = self
            .total
            .clone()
            .try_acquire_owned()
            .map_err(|_| Reason::ConcurrencyCap)?;
        let capability = self.per_capability.take(via)?;
        Ok(WaiterPermit {
            _total: total,
            _capability: capability,
        })
    }

    /// Long-polls open now.
    pub(crate) fn open(&self) -> usize {
        self.size.saturating_sub(self.total.available_permits())
    }
}

struct PoolState {
    sem: Arc<Semaphore>,
    per_via: ViaCounter,
}

/// The six route pools.
pub(crate) struct PoolSet {
    pools: [PoolState; 6],
}

/// A route pool permit, its per-`via` count and the in-flight gauge of its pool; all release on drop.
#[derive(Debug)]
pub(crate) struct RoutePermit {
    _permit: OwnedSemaphorePermit,
    _via: CapabilityPermit,
    _gauge: InFlightGuard,
}

/// A pre-auth permit and its gauge; both release on drop.
#[derive(Debug)]
pub(crate) struct PreAuthPermit {
    _permit: OwnedSemaphorePermit,
    _gauge: InFlightGuard,
}

impl std::fmt::Debug for CapabilityPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilityPermit").finish_non_exhaustive()
    }
}

impl PreAuthPermit {
    pub(crate) fn take(sem: &Arc<Semaphore>) -> Result<Self, Reason> {
        let permit = sem
            .clone()
            .try_acquire_owned()
            .map_err(|_| Reason::ConcurrencyCap)?;
        Ok(PreAuthPermit {
            _permit: permit,
            _gauge: InFlight::enter("pre_auth"),
        })
    }
}

impl PoolSet {
    pub(crate) fn new(cfg: &PoolConfig) -> Self {
        let state = |pool: Pool| {
            let l = cfg.limits(pool);
            PoolState {
                sem: Arc::new(Semaphore::new(l.total)),
                per_via: ViaCounter::new(l.per_caller),
            }
        };
        PoolSet {
            pools: Pool::ALL.map(state),
        }
    }

    fn state(&self, pool: Pool) -> &PoolState {
        &self.pools[pool.index()]
    }

    /// Takes a permit of `pool` for `via`: the per-`via` count first, then the pool, so a capped `via` never occupies a pool slot, not
    /// even for an instant. A refusal at either releases whatever was taken (by drop).
    pub(crate) fn take(&self, pool: Pool, via: &str) -> Result<RoutePermit, Reason> {
        let st = self.state(pool);
        let per_via = st.per_via.take(via)?;
        let permit = st
            .sem
            .clone()
            .try_acquire_owned()
            .map_err(|_| Reason::ConcurrencyCap)?;
        Ok(RoutePermit {
            _permit: permit,
            _via: per_via,
            _gauge: InFlight::enter(pool.label()),
        })
    }

    /// Test hook: free permits of `pool` right now.
    pub(crate) fn available(&self, pool: Pool) -> usize {
        self.state(pool).sem.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_jobs_defaults_env_label_and_all() {
        let d = PoolConfig::default();
        assert_eq!(
            d.limits(Pool::BrokerJobs),
            PoolLimits {
                total: 32,
                per_caller: 32
            }
        );
        assert_eq!(Pool::BrokerJobs.label(), "broker_jobs");
        assert_eq!(Pool::ALL.len(), 6);
        assert!(Pool::ALL.contains(&Pool::BrokerJobs));
        let mut idx: Vec<usize> = Pool::ALL.iter().map(|p| p.index()).collect();
        idx.sort_unstable();
        idx.dedup();
        assert_eq!(idx, vec![0, 1, 2, 3, 4, 5]);
        let total = "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS";
        let cap = "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_BROKER_JOBS";
        let with = |pairs: &[(&str, &str)]| {
            PoolConfig::from_lookup(&|n: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, v)| v.to_string())
            })
        };
        let ok = with(&[(total, "10"), (cap, "4")]).unwrap();
        assert_eq!(
            ok.limits(Pool::BrokerJobs),
            PoolLimits {
                total: 10,
                per_caller: 4
            }
        );
        let e = with(&[(total, "4"), (cap, "5")]).unwrap_err().to_string();
        assert!(e.contains(cap), "{e}");
        assert!(with(&[(total, "0")]).is_err());
        assert!(with(&[(total, "1025")]).is_err());
        assert!(with(&[(cap, "0")]).is_err());
        assert!(with(&[(cap, "1025")]).is_err());
    }

    fn set(total: usize, per_caller: usize) -> PoolSet {
        let l = PoolLimits { total, per_caller };
        PoolSet::new(&PoolConfig {
            llm: l,
            mcp: l,
            mcp_nested: l,
            other: l,
            egress: l,
            broker_jobs: l,
            run_waiters: l,
        })
    }

    #[test]
    fn take_refuses_when_the_pool_is_full() {
        let s = set(2, 2);
        let _a = s.take(Pool::Llm, "a").unwrap();
        let _b = s.take(Pool::Llm, "b").unwrap();
        assert!(matches!(
            s.take(Pool::Llm, "c"),
            Err(Reason::ConcurrencyCap)
        ));
        assert!(s.take(Pool::Mcp, "c").is_ok(), "another pool is unaffected");
    }

    #[test]
    fn take_refuses_when_the_via_cap_is_full_but_admits_another_via() {
        let s = set(4, 1);
        let _a = s.take(Pool::Llm, "a").unwrap();
        assert!(matches!(
            s.take(Pool::Llm, "a"),
            Err(Reason::ConcurrencyCap)
        ));
        assert_eq!(
            s.available(Pool::Llm),
            3,
            "the refused take released its pool permit"
        );
        assert!(s.take(Pool::Llm, "b").is_ok());
    }

    #[test]
    fn dropping_a_permit_frees_both_the_pool_and_the_via_count() {
        let s = set(1, 1);
        let a = s.take(Pool::Other, "a").unwrap();
        assert_eq!(s.available(Pool::Other), 0);
        drop(a);
        assert_eq!(s.available(Pool::Other), 1);
        assert!(s.take(Pool::Other, "a").is_ok());
    }

    #[test]
    fn nested_depth_uses_the_nested_pool() {
        assert_eq!(Pool::Mcp.at_depth(1), Pool::Mcp);
        assert_eq!(Pool::Mcp.at_depth(2), Pool::McpNested);
        assert_eq!(Pool::Mcp.at_depth(3), Pool::McpNested);
        assert_eq!(
            Pool::Llm.at_depth(3),
            Pool::Llm,
            "only /mcp has a nested pool"
        );
        let s = set(1, 1);
        let _top = s.take(Pool::Mcp, "capability:x").unwrap();
        assert!(matches!(
            s.take(Pool::Mcp, "capability:y"),
            Err(Reason::ConcurrencyCap)
        ));
        assert!(
            s.take(Pool::Mcp.at_depth(2), "capability:y").is_ok(),
            "the nested pool is separate"
        );
    }

    #[test]
    fn pre_auth_permit_releases_on_drop() {
        let sem = Arc::new(Semaphore::new(1));
        let p = PreAuthPermit::take(&sem).unwrap();
        assert!(matches!(
            PreAuthPermit::take(&sem),
            Err(Reason::ConcurrencyCap)
        ));
        drop(p);
        assert!(PreAuthPermit::take(&sem).is_ok());
    }
}

//! The job gate: one function that runs after every verify that can grant egress, on both data planes. A token of a Job
//! (`broker-job`, or `broker-scoped` with a `jid`) is accepted only while the coordinator's registry says the Job lives and,
//! where binding applies, only from the pod the registry recorded for it. Every other token class passes through untouched.
//!
//! Liveness is checked in every mode. Binding follows `KUBECLAW_BROKER_POD_BINDING`: `off` compares nothing, `audit` (the
//! default) compares, counts and logs but admits, `enforce` refuses anything but a match. A scoped token is always bound,
//! whatever the variable says. Nothing here turns an error into an admission.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{header, HeaderValue, StatusCode};
use uuid::Uuid;

use super::{DecisionCtx, Deny};
use crate::egress_report::Reason;
use crate::job_registry::{JobRegistry, Lookup};
use crate::token::{Claims, JobTokenKind};

/// The environment variable that selects the binding mode.
pub const POD_BINDING_VAR: &str = "KUBECLAW_BROKER_POD_BINDING";

/// How long one audit warning for a `jid` suppresses the next: the shortest lifetime of a live cache entry.
const WARN_WINDOW: Duration = Duration::from_secs(8);
/// Most `jid`s the warning memory holds before it forgets the old ones.
const WARN_MEMORY: usize = 10_000;

/// Whether a Job token must come from its own pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingMode {
    /// Liveness only.
    Off,
    /// Compare, count and log a mismatch; admit. The default.
    Audit,
    /// Refuse anything but a match.
    Enforce,
}

impl BindingMode {
    /// Exact lower case; unset or empty is `Audit`; anything else is an error naming the variable.
    pub fn parse(raw: Option<&str>) -> anyhow::Result<BindingMode> {
        match raw {
            None | Some("") | Some("audit") => Ok(BindingMode::Audit),
            Some("off") => Ok(BindingMode::Off),
            Some("enforce") => Ok(BindingMode::Enforce),
            Some(other) => anyhow::bail!(
                "{POD_BINDING_VAR} must be one of off, audit or enforce (lower case), got {other:?}"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BindingMode::Off => "off",
            BindingMode::Audit => "audit",
            BindingMode::Enforce => "enforce",
        }
    }
}

/// What the gate admitted: what a data plane needs to keep checking the Job while a tunnel stays open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobRef {
    pub jid: Uuid,
    /// The token's expiry, seconds since the epoch.
    pub exp: i64,
    /// Whether binding applied to this token (scoped, or `enforce`).
    pub binds: bool,
    pub kind: JobTokenKind,
}

/// The registry client and the binding mode.
pub struct JobGate {
    registry: Option<Arc<JobRegistry>>,
    mode: BindingMode,
    /// When each `jid` last had an audit warning.
    warned: Mutex<HashMap<Uuid, Instant>>,
    /// Whether the missing-peer line was written.
    peer_logged: AtomicBool,
    /// Test harnesses only: admit every token. Absent from a production build.
    #[cfg(any(test, feature = "test-support"))]
    bypass: bool,
}

impl JobGate {
    /// `registry` is `None` when the catalog names no registry: every Job token is then refused.
    pub fn new(registry: Option<Arc<JobRegistry>>, mode: BindingMode) -> JobGate {
        JobGate {
            registry,
            mode,
            warned: Mutex::new(HashMap::new()),
            peer_logged: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            bypass: false,
        }
    }

    /// A gate that admits every token, for harnesses that do not exercise Jobs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_bypass() -> JobGate {
        JobGate {
            bypass: true,
            ..JobGate::new(None, BindingMode::Off)
        }
    }

    pub fn registry(&self) -> Option<&Arc<JobRegistry>> {
        self.registry.as_ref()
    }

    pub fn mode(&self) -> BindingMode {
        self.mode
    }
}

/// What an open Job tunnel asks again every few seconds: whether the Job still lives and, when binding applied at the
/// open, whether the registered address is still the connection's. `None` keeps the tunnel; a reason closes it. It reads
/// the same cache as the gate (stale grace included), and an answer the gate would refuse is refused here too.
pub(crate) async fn recheck_job(
    registry: &JobRegistry,
    job: &JobRef,
    peer: Option<SocketAddr>,
) -> Option<Reason> {
    match registry.lookup(job.jid, job.exp).await {
        Lookup::Ended => Some(Reason::JobEnded),
        Lookup::Unknown => Some(Reason::JobUnknown),
        Lookup::Unavailable => Some(Reason::RegistryUnavailable),
        Lookup::Live { pod_ip } if job.binds => match compare(peer, pod_ip) {
            Outcome::Match => None,
            Outcome::Mismatch | Outcome::PeerMissing => Some(Reason::PeerMismatch),
            Outcome::Unregistered => Some(Reason::PeerUnregistered),
        },
        Lookup::Live { .. } => None,
    }
}

/// Builds the production gate from the raw settings and the catalog: the mode (`KUBECLAW_BROKER_POD_BINDING`), the stale
/// grace (`KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`) and the registry URL derived from the catalog's gateway entry.
/// Returns the gate and the operator lines to print at start (stderr, without the `kubeclaw-broker: ` prefix).
pub fn startup(
    mode_raw: Option<&str>,
    grace_raw: Option<&str>,
    entries: &[crate::catalog::CatalogEntry],
    keyring: &crate::token::KeyRing,
) -> anyhow::Result<(JobGate, Vec<String>)> {
    let mode = BindingMode::parse(mode_raw)?;
    let grace = crate::job_registry::parse_grace(grace_raw)?;
    let mut lines = Vec::new();
    let registry = match crate::job_registry::registry_url_base(entries) {
        Some(url) => {
            lines.push(format!(
                "job registry at {url}; pod binding {}; stale grace {} s",
                mode.as_str(),
                grace.as_secs()
            ));
            let transport = crate::job_registry::HttpTransport::new(url, keyring.clone())?;
            Some(Arc::new(JobRegistry::new(Arc::new(transport), grace)))
        }
        None => {
            lines.push(
                "no job registry URL: the catalog has no kubeclaw-gateway entry; job tokens are refused until it has one"
                    .to_string(),
            );
            None
        }
    };
    if mode != BindingMode::Enforce {
        lines.push(format!(
            "pod binding is {}: an unscoped job token presented from another pod is accepted; scoped tokens are always \
             bound; switch to enforce when kubeclaw_broker_pod_binding_total shows only outcome=\"match\"",
            mode.as_str()
        ));
    }
    Ok((JobGate::new(registry, mode), lines))
}

/// The gate. Run it on the claims of every verified token that can grant egress; `peer` is the connection's address
/// (`RequestMeta.peer`) and `entry_label` names the entry for the operator log.
pub(crate) async fn job_gate(
    ctx: &DecisionCtx<'_>,
    claims: &Claims,
    peer: Option<SocketAddr>,
    entry_label: &str,
) -> Result<Option<JobRef>, Deny> {
    match claims.job_kind() {
        JobTokenKind::NotJob => Ok(None),
        JobTokenKind::Legacy => {
            crate::metrics::legacy_job_token();
            Ok(None)
        }
        kind => ctx.0.job_gate.admit(claims, kind, peer, entry_label).await,
    }
}

/// How the presented address compares with the registered one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Match,
    Mismatch,
    PeerMissing,
    Unregistered,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Match => "match",
            Outcome::Mismatch => "mismatch",
            Outcome::PeerMissing => "peer_missing",
            Outcome::Unregistered => "unregistered",
        }
    }
}

/// An IPv4-mapped IPv6 address is the IPv4 address it wraps; everything else is unchanged.
fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn compare(peer: Option<SocketAddr>, registered: Option<IpAddr>) -> Outcome {
    match (peer, registered) {
        (None, _) => Outcome::PeerMissing,
        (Some(_), None) => Outcome::Unregistered,
        (Some(p), Some(r)) => {
            if normalize(p.ip()) == normalize(r) {
                Outcome::Match
            } else {
                Outcome::Mismatch
            }
        }
    }
}

impl JobGate {
    async fn admit(
        &self,
        claims: &Claims,
        kind: JobTokenKind,
        peer: Option<SocketAddr>,
        entry: &str,
    ) -> Result<Option<JobRef>, Deny> {
        #[cfg(any(test, feature = "test-support"))]
        if self.bypass {
            return Ok(None);
        }
        let Ok(jid) = Uuid::parse_str(&claims.jid) else {
            return Err(refuse(
                Reason::JobUnknown,
                entry,
                &claims.jid,
                "malformed job id",
            ));
        };
        let Some(registry) = &self.registry else {
            return Err(refuse(
                Reason::RegistryUnavailable,
                entry,
                &claims.jid,
                "no job registry is configured",
            ));
        };
        let binds = kind == JobTokenKind::Scoped || self.mode == BindingMode::Enforce;
        // The re-fetch loop only helps when an address will be compared and there is a peer to compare it with.
        let lookup = if binds && peer.is_some() {
            registry.lookup_bound(jid, claims.exp).await
        } else {
            registry.lookup(jid, claims.exp).await
        };
        let registered = match lookup {
            Lookup::Live { pod_ip } => pod_ip,
            Lookup::Ended => return Err(refuse(Reason::JobEnded, entry, &claims.jid, "job ended")),
            Lookup::Unknown => {
                return Err(refuse(
                    Reason::JobUnknown,
                    entry,
                    &claims.jid,
                    "job unknown",
                ))
            }
            Lookup::Unavailable => {
                return Err(refuse(
                    Reason::RegistryUnavailable,
                    entry,
                    &claims.jid,
                    "registry unavailable",
                ))
            }
        };
        let job = JobRef {
            jid,
            exp: claims.exp,
            binds,
            kind,
        };
        if !binds && self.mode == BindingMode::Off {
            return Ok(Some(job));
        }
        let outcome = compare(peer, registered);
        let mode = if binds { "enforce" } else { "audit" };
        crate::metrics::pod_binding(mode, outcome.label());
        if !binds {
            if outcome == Outcome::Mismatch {
                self.warn_once(jid, peer, registered);
            }
            return Ok(Some(job));
        }
        match outcome {
            Outcome::Match => Ok(Some(job)),
            Outcome::Mismatch => Err(refuse(
                Reason::PeerMismatch,
                entry,
                &claims.jid,
                "presented from another pod",
            )),
            Outcome::PeerMissing => {
                self.log_missing_peer();
                Err(refuse(
                    Reason::PeerMismatch,
                    entry,
                    &claims.jid,
                    "no peer address",
                ))
            }
            Outcome::Unregistered => Err(refuse(
                Reason::PeerUnregistered,
                entry,
                &claims.jid,
                "no pod address registered",
            )),
        }
    }

    /// The audit line of a mismatch, once per cache lifetime of the `jid`.
    fn warn_once(&self, jid: Uuid, peer: Option<SocketAddr>, registered: Option<IpAddr>) {
        {
            let mut seen = self.warned.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if seen.len() >= WARN_MEMORY {
                seen.retain(|_, at| now.duration_since(*at) < WARN_WINDOW);
                if seen.len() >= WARN_MEMORY {
                    seen.clear();
                }
            }
            if seen
                .get(&jid)
                .is_some_and(|at| now.duration_since(*at) < WARN_WINDOW)
            {
                return;
            }
            seen.insert(jid, now);
        }
        let (Some(peer), Some(registered)) = (peer, registered) else {
            return;
        };
        crate::proxy::log_line(format!(
            "kubeclaw-broker: pod binding (audit): job {jid} presented from {}, registered {registered}; allowed",
            normalize(peer.ip())
        ));
    }

    fn log_missing_peer(&self) {
        if !self.peer_logged.swap(true, Ordering::Relaxed) {
            crate::proxy::log_line(
                "kubeclaw-broker: a job token was refused because the request has no peer address; the data plane or the \
                 network hides pod addresses (kubeclaw_broker_pod_binding_total{outcome=\"peer_missing\"})"
                    .to_string(),
            );
        }
    }
}

/// Counts and builds one refusal: statuses and texts are the ones in the docs, `503` ones carry `Retry-After: 1`.
fn refuse(reason: Reason, entry: &str, jid: &str, detail: &str) -> Deny {
    crate::metrics::job_token_refused(reason.as_str());
    let (status, public, retry) = match reason {
        Reason::JobEnded => (
            StatusCode::FORBIDDEN,
            "this token belongs to a job that has ended",
            false,
        ),
        Reason::JobUnknown => (
            StatusCode::FORBIDDEN,
            "this token belongs to a job the platform does not know",
            false,
        ),
        Reason::PeerMismatch => (
            StatusCode::FORBIDDEN,
            "this token cannot be used from this pod",
            false,
        ),
        Reason::PeerUnregistered => (
            StatusCode::SERVICE_UNAVAILABLE,
            "this job's pod is not registered yet; retry",
            true,
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the job registry is unavailable; retry",
            true,
        ),
    };
    let mut deny = Deny::opaque(
        status,
        format!("job gate refused entry '{entry}' job {jid}: {detail}"),
        public,
        reason,
    );
    if retry {
        deny.headers
            .push((header::RETRY_AFTER, HeaderValue::from_static("1")));
    }
    deny
}

#[cfg(test)]
#[path = "job_tests.rs"]
mod tests;

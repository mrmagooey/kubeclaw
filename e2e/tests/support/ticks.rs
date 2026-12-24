//! The coordinator's test-only background-tick knobs as the e2e overlay sets them (e2e/manifests/kustomization.yaml), and the
//! waits derived from them. The e2e tests never hard-code a tick: a "nothing more arrives" check waits a whole number of these
//! ticks plus margin, and a "within N ticks" budget is N times the knob.
//!
//! Two guards keep a too-short wait from passing vacuously: e2e/tests/overlay_ticks.rs (no cluster) pins these constants against
//! the overlay and the mirrored product constants against the coordinator source, and `ensure_overlay_ticks` (cluster tests)
//! refuses to run against a coordinator Deployment that does not carry the same values.
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Result};

/// `KUBECLAW_HOOK_NOTICE_TICK_SECS` in the overlay (production default 10).
pub const HOOK_NOTICE_TICK_SECS: u64 = 2;
/// `KUBECLAW_TASK_EVENT_TICK_SECS` in the overlay (production default 5).
pub const TASK_EVENT_TICK_SECS: u64 = 2;
/// `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` in the overlay (production default 30). 10 s, not shorter: three failed probes open the
/// breaker, so a healthy capability that stalls on a busy node stays usable for ~45-60 s (3 x (10 s +- 20% + the 5 s timeout))
/// before its tools vanish from other tests' turns, while health still moves 3x faster than in production.
pub const CAPABILITY_PROBE_INTERVAL_SECS: u64 = 10;

/// Every knob with the value the overlay sets: what overlay_ticks.rs and `ensure_overlay_ticks` compare.
pub const OVERLAY_TICK_SECS: &[(&str, u64)] = &[
    ("KUBECLAW_HOOK_NOTICE_TICK_SECS", HOOK_NOTICE_TICK_SECS),
    ("KUBECLAW_TASK_EVENT_TICK_SECS", TASK_EVENT_TICK_SECS),
    (
        "KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS",
        CAPABILITY_PROBE_INTERVAL_SECS,
    ),
];

pub const HOOK_NOTICE_TICK: Duration = Duration::from_secs(HOOK_NOTICE_TICK_SECS);
pub const TASK_EVENT_TICK: Duration = Duration::from_secs(TASK_EVENT_TICK_SECS);
pub const CAPABILITY_PROBE_INTERVAL: Duration = Duration::from_secs(CAPABILITY_PROBE_INTERVAL_SECS);

/// Mirrors `ProbeConfig::default().jitter` (0.2) as a percentage: a probe starts within `interval * (1 +- 20%)` of the last.
pub const PROBE_JITTER_PERCENT: u32 = 20;
/// Mirrors `ProbeConfig::default().timeout`: one probe takes at most this long.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Mirrors `crate::lifecycle::backoff(0)`: a failed task-event delivery is retried this long after the failure (not a tick, not
/// configurable).
pub const TASK_EVENT_FIRST_RETRY: Duration = Duration::from_secs(5);

/// How often a condition poll re-reads an outcome that a tick produces (well under every tick above).
pub const TICK_POLL: Duration = Duration::from_millis(250);
/// The same for a poll whose every read spawns a process (Postgres through `psql_scalar`, two cluster-client calls; the admin
/// CLI): slower, so polling does not churn processes on the node more than the ticks themselves.
pub const SLOW_POLL: Duration = Duration::from_secs(1);

/// The wait behind a "nothing more arrives" hook-notice assertion: two full worker ticks (so at least one whole pass starts and
/// finishes after the moment being checked) plus 2 s for the pass and the delivery itself. 6 s at the overlay's 2 s.
pub fn hook_notice_settle() -> Duration {
    HOOK_NOTICE_TICK * 2 + Duration::from_secs(2)
}

/// The longest gap between the starts of two consecutive probes: `interval * (1 + jitter)`.
pub fn probe_max_gap() -> Duration {
    CAPABILITY_PROBE_INTERVAL * (100 + PROBE_JITTER_PERCENT) / 100
}

/// The time `n` consecutive probes can take: `n * (max gap + probe timeout)`. Callers add their own fixed slack.
pub fn probe_ticks(n: u32) -> Duration {
    (probe_max_gap() + PROBE_TIMEOUT) * n
}

/// Waits until capability `name` is not `unreachable` (the only health state whose tools are hidden from turns): immediate when it
/// is `unknown`/`healthy`/`degraded`, else up to two probes plus 30 s. For a file whose next turn needs the capability's tools right
/// after an operation that can trip the breaker (a scale to zero, a rollout restart).
pub fn wait_capability_reachable(admin: &super::AdminSession, name: &str) -> Result<()> {
    let status = || -> Result<serde_json::Value> {
        Ok(
            admin.json(&["registry", "get", "capability", "--name", name])?["health"]["status"]
                .clone(),
        )
    };
    super::wait_until(
        &format!("capability {name} to be reachable (health not `unreachable`)"),
        probe_ticks(2) + Duration::from_secs(30),
        SLOW_POLL,
        || {
            let s = status()?;
            Ok((s.is_string() && s != "unreachable").then_some(()))
        },
        || format!("{:?}", status()),
    )
}

/// Refuses (`HARNESS_BROKEN`) when the cluster's coordinator Deployment does not set every knob to the value above: a cluster
/// brought up from an older overlay runs the production ticks, and a wait derived from the overlay's shorter value would then
/// pass a "nothing arrived" check without having waited a tick. Read once per process.
pub fn ensure_overlay_ticks() -> Result<()> {
    static CHECKED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let r = CHECKED.get_or_init(|| {
        let mut wrong = Vec::new();
        for (var, want) in OVERLAY_TICK_SECS {
            let jsonpath = format!(r#"jsonpath={{.spec.template.spec.containers[0].env[?(@.name=="{var}")].value}}"#);
            let got = super::kubectl(&["-n", super::NAMESPACE, "get", "deployment/coordinator", "-o", &jsonpath])
                .map_err(|e| format!("reading {var} from deployment/coordinator: {e:#}"))?;
            if got.trim() != want.to_string() {
                wrong.push(format!("{var}={:?} (the e2e waits assume {want})", got.trim()));
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "HARNESS_BROKEN: the coordinator does not run the e2e overlay's tick knobs: {}; redeploy it from e2e/manifests (./cluster-up.sh)",
                wrong.join(", ")
            ))
        }
    });
    match r {
        Ok(()) => Ok(()),
        Err(e) => bail!("{e}"),
    }
}

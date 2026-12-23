//! The live gate pre-check of a capability-started background run (spec 5.3): before a call is stored for the park, the run's sibling
//! denials and the per-task, per-user and hourly prompt limits are read. The authoritative re-check is `park_run`'s, under the
//! per-principal lock; this one only spares the model a park that would be refused anyway, and it fails closed.
//!
//! The check does not exclude the calling run's own pending or denied rows. That is safe: it runs while the run is `running`, so the
//! run has no pending parked request of its own (a run parks once, then waits), and its own denials are already recorded in the
//! execution's `TurnApprovals` before the gate reaches this point.

use kubeclaw_store::approval_request::{capability_park_check, CapabilityParkLimits, ParkCheck};
use sqlx::PgPool;
use uuid::Uuid;

use super::approval::{ApprovalKey, Refusal};

/// What the gate needs to pre-check a capability run's park. Built only from the run's stored `started_by`, never from the manifest.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CapabilityGate {
    pub run: Uuid,
    pub principal: Uuid,
    pub limits: CapabilityParkLimits,
}

impl CapabilityGate {
    /// The gate of a run, from its STORED `started_by` (`started_by_capability`); `None` for every other run, whatever its manifest says.
    pub(crate) fn for_run(
        started_by_capability: bool,
        run: Uuid,
        principal: Uuid,
        limits: CapabilityParkLimits,
    ) -> Option<Self> {
        started_by_capability.then_some(CapabilityGate {
            run,
            principal,
            limits,
        })
    }
}

/// `Ok` when the park may be tried; else the refusal the model is shown. Any store error is `CannotWait` (fail closed).
pub(crate) async fn precheck(
    pool: &PgPool,
    cap: &CapabilityGate,
    tool: &str,
    key: &ApprovalKey,
) -> Result<(), Refusal> {
    let mut conn = pool.acquire().await.map_err(|_| Refusal::CannotWait)?;
    let matches = |digest: &str, reasons: &serde_json::Value| {
        ApprovalKey::stored(tool, digest, reasons) == *key
    };
    match capability_park_check(
        &mut conn,
        cap.run,
        cap.principal,
        tool,
        &matches,
        &cap.limits,
    )
    .await
    {
        Ok(ParkCheck::Clear) => Ok(()),
        Ok(ParkCheck::RepeatDeclined) => Err(Refusal::RepeatDeclined),
        Ok(ParkCheck::Backlog) => Err(Refusal::ApprovalBacklog),
        Err(error) => {
            tracing::warn!(?error, run = %cap.run, "the capability park pre-check failed; the call is refused");
            Err(Refusal::CannotWait)
        }
    }
}

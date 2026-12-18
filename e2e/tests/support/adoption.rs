//! The pure half of keyring adoption (docs/specs/2026-10-27-v2-test-speed.md D7, section 5.1): `shared_ring()` adopts the Secret's key
//! instead of regenerating it and restarting broker and coordinator only when this function says every condition holds.

/// The annotation written on Secret `broker-signing-key` and on both Deployments' pod templates by a bring-up. Equal values prove the
/// running pods were started from this Secret; the value changes only when the key does.
pub const KEYRING_MARKER: &str = "kubeclaw.io/e2e-keyring-generation";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolloutStatus {
    /// `metadata.generation`
    pub generation: i64,
    /// `status.observedGeneration`
    pub observed_generation: i64,
    /// `status.replicas`, `status.updatedReplicas`, `status.readyReplicas` (a missing field is 0)
    pub replicas: i64,
    pub updated: i64,
    pub ready: i64,
}

impl RolloutStatus {
    /// The controller has seen the latest template, at least one pod exists and every pod is updated and ready (no old pod left
    /// counted, none still coming up).
    pub fn complete(&self) -> bool {
        self.observed_generation == self.generation
            && self.replicas >= 1
            && self.updated == self.replicas
            && self.ready == self.replicas
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BringUpReason {
    SecretUnparsable,
    NoMarker,
    MarkerMismatch,
    RolloutIncomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyringDecision {
    Adopt,
    BringUp(BringUpReason),
}

/// `secret_parses`: the Secret's `keyring.json` parsed with `KeyRing::from_json`. `templates`: the marker on the broker and the
/// coordinator pod templates. `rollouts`: their rollout status. Adopt only when ALL hold; the first failing condition is the reason.
pub fn keyring_adoption(
    secret_parses: bool,
    secret_marker: Option<&str>,
    templates: [Option<&str>; 2],
    rollouts: [RolloutStatus; 2],
) -> KeyringDecision {
    if !secret_parses {
        return KeyringDecision::BringUp(BringUpReason::SecretUnparsable);
    }
    let Some(marker) = secret_marker else {
        return KeyringDecision::BringUp(BringUpReason::NoMarker);
    };
    if templates.iter().any(|t| *t != Some(marker)) {
        return KeyringDecision::BringUp(BringUpReason::MarkerMismatch);
    }
    if rollouts.iter().any(|r| !r.complete()) {
        return KeyringDecision::BringUp(BringUpReason::RolloutIncomplete);
    }
    KeyringDecision::Adopt
}

/// After an `Adopt` decision: do the pods of one Deployment still need settling? A Deployment's status counts do not include pods being
/// deleted, so a "complete" rollout can still have an old-key pod `Terminating` that answers the Service. True (wait, then adopt) when any
/// pod has a deletionTimestamp or there are more pods than replicas; false (adopt now) otherwise, so the fast path stays fast.
pub fn adopt_needs_settle(pod_count: usize, terminating: usize, replicas: i64) -> bool {
    terminating > 0 || (pod_count as i64) > replicas
}

/// Whether the pods of a Deployment whose `spec.replicas` is `replicas` have settled after its rollout reported success (`pods` match
/// the selector, `terminating` of them have a deletionTimestamp). One replica (and 0, as before): exactly one pod, terminating or not,
/// so the old generation has fully gone. Several replicas (the HA profile's coordinator): exactly `replicas` pods not terminating; a
/// replaced active coordinator drains for up to its window while it terminates, is out of the Service's endpoints, and is not waited for.
pub fn rollout_settled(pods: usize, terminating: usize, replicas: usize) -> bool {
    if replicas <= 1 {
        return pods == 1;
    }
    pods.saturating_sub(terminating) == replicas
}

/// The `rollout status` timeout for a Deployment of `replicas` pods: `base` for one, `base` per pod for several (a rolling update
/// replaces them one at a time, each waiting for the new pod to be Ready).
pub fn rollout_timeout_for(base: std::time::Duration, replicas: usize) -> std::time::Duration {
    if replicas <= 1 {
        return base;
    }
    base * replicas as u32
}

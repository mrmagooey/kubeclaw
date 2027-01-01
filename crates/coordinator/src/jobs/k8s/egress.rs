//! Egress profiles: the pod- and container-level changes a bound profile makes, and the egress gate.

use super::*;

/// The pod- and container-level changes of a bound profile. The init container, the user, seccomp, the read-only
/// root, the volumes and the env are never touched; `allowPrivilegeEscalation` becomes true only with `NET_RAW`.
pub(super) fn apply_egress_profile(pod_spec: &mut serde_json::Value, p: &crate::egress::Profile) {
    if p.dns == crate::egress::DnsMode::Cluster {
        if let Some(o) = pod_spec.as_object_mut() {
            o.remove("dnsConfig");
        }
        pod_spec["dnsPolicy"] = serde_json::json!("ClusterFirst");
    }
    if p.ping {
        pod_spec["securityContext"]["sysctls"] =
            serde_json::json!([{ "name": "net.ipv4.ping_group_range", "value": "0 2147483647" }]);
    }
    if p.net_raw() {
        let sc = &mut pod_spec["containers"][0]["securityContext"];
        sc["capabilities"] = serde_json::json!({ "drop": ["ALL"], "add": ["NET_RAW"] });
        sc["allowPrivilegeEscalation"] = serde_json::json!(true);
    }
}

/// H12/T11: the `host:port` to inject, or `None`. The Job must name a `Public` or `Tcp` catalog entry among its
/// token's `creds` AND the operator must have set `KUBECLAW_BROKER_PROXY_URL`.
pub(super) fn proxy_for<'a>(
    runner_proxy: &'a Option<String>,
    creds: &[CredentialId],
    catalog: &Catalog,
) -> Option<&'a str> {
    runner_proxy
        .as_deref()
        .filter(|_| crate::jobs::has_connect_cred(creds, catalog))
}

/// A sandbox row with `network: none` gets no broker token, no token Secret and no workload label.
pub(super) fn sandbox_no_network(tool: &ToolManifestRow) -> bool {
    tool.sandbox
        .as_ref()
        .is_some_and(|s| s.network == crate::jobs::SandboxNetwork::None)
}

/// The name an egress profile binding is resolved under, or `None` when no profile may apply. A registry tool resolves
/// by its own name; a sandbox row only for `network: profile`, by `sandbox:<name>` (never by the row name `sandbox-<name>`).
pub(super) fn egress_key(tool: &ToolManifestRow) -> Option<&str> {
    match &tool.sandbox {
        None => Some(&tool.name),
        Some(s) if s.network == crate::jobs::SandboxNetwork::Profile => Some(&s.egress_name),
        Some(_) => None,
    }
}

/// Whether the row needs an operator binding under its `egress_key` and must be refused without one: a `network: profile` sandbox, or
/// a registry tool that declares `network: "profile"`. The one reader of `ToolManifestRow::network`.
pub(crate) fn requires_profile(tool: &ToolManifestRow) -> bool {
    match &tool.sandbox {
        Some(s) => s.network == crate::jobs::SandboxNetwork::Profile,
        None => tool.network == Some(kubeclaw_store::registry::ToolNetwork::Profile),
    }
}

/// The egress gate of a row, shared by the real and the fake runner (and the trait default): `Missing` when the row requires a
/// binding and none names its key.
pub(crate) fn egress_gate_of(profiles: &crate::egress::EgressProfiles, tool: &ToolManifestRow) -> crate::egress::EgressGate {
    match egress_key(tool) {
        Some(k) => match profiles.gate(k, &tool.image) {
            crate::egress::EgressGate::Unbound if requires_profile(tool) => crate::egress::EgressGate::Missing,
            gate => gate,
        },
        None => crate::egress::EgressGate::Unbound,
    }
}

/// docs/specs/2026-12-24-v2-task-target-scope.md: a call of a scoped task would run under an operator egress profile, whose pod
/// the task's target scope cannot confine. The turn layer refuses first; this is the runner's own lock.
#[derive(Debug)]
pub(crate) struct ScopedProfilePod {
    pub(crate) key: String,
}

impl std::fmt::Display for ScopedProfilePod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' resolves to an egress profile, which a task with a target scope may not use", self.key)
    }
}

impl std::error::Error for ScopedProfilePod {}

/// What a call's pod runs under, as far as egress goes (docs/specs/2026-12-24-v2-task-target-scope.md).
#[derive(Debug, Clone, Copy)]
pub enum EgressChoice<'a> {
    /// No operator egress profile applies.
    None,
    /// An operator egress profile applies to an unscoped call: the pod carries the `kubeclaw.io/egress-profile` label.
    Profile(&'a crate::egress::Profile),
    /// A scoped call with a profile: the pod follows the profile's pod-level changes but carries the task-scope labels of `root`
    /// (never the profile label), so the coordinator-written `kc-task-<root>` policy governs it.
    Scoped { profile: &'a crate::egress::Profile, root: uuid::Uuid },
}

impl<'a> EgressChoice<'a> {
    /// The profile whose pod-level changes apply, scoped or not.
    pub fn profile(&self) -> Option<&'a crate::egress::Profile> {
        match *self {
            Self::None => None,
            Self::Profile(p) | Self::Scoped { profile: p, .. } => Some(p),
        }
    }
}

impl<'a> From<Option<&'a crate::egress::Profile>> for EgressChoice<'a> {
    fn from(p: Option<&'a crate::egress::Profile>) -> Self {
        p.map_or(Self::None, Self::Profile)
    }
}

/// The pod template labels an egress choice adds: the profile label, or the task-scope labels. `kubeclaw.io/workload` stays
/// for both: the base policy that selects it is what confines a scoped pod whose own policy is missing.
pub(super) fn apply_egress_labels(job_json: &mut serde_json::Value, egress: &EgressChoice<'_>) {
    let labels = &mut job_json["spec"]["template"]["metadata"]["labels"];
    match egress {
        EgressChoice::None => {}
        EgressChoice::Profile(p) => labels["kubeclaw.io/egress-profile"] = serde_json::json!(p.name),
        EgressChoice::Scoped { profile, root } => {
            let dns = profile.dns == crate::egress::DnsMode::Cluster;
            for (k, v) in super::scope_policy::pod_labels(*root, dns) {
                labels[k] = serde_json::json!(v);
            }
        }
    }
}

/// Why a call's egress could not be decided or applied. Everything but `Other` is a scoped call refused before anything exists.
#[derive(Debug)]
pub(crate) enum EgressRefusal {
    /// The gate is off and the call would run under an operator profile (the turn layer normally refuses first).
    GateOff(ScopedProfilePod),
    /// A `cidr` target lies inside the operator's deny ranges or outside its allow-list.
    TargetDenied,
    /// The task's network policies could not be ensured (an API error, a 403, or a foreign object in the way).
    PolicyFailed,
    /// The profile gate differs from the one the call was admitted under (a reload in between); carries `egress::changed_message`.
    Changed(String),
    /// A registry tool that declares `network: "profile"` has no binding; carries `egress::unbound_message`.
    Missing(String),
    /// An image mismatch, a missing binding or any other configuration error.
    Other(anyhow::Error),
}

impl std::fmt::Display for EgressRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GateOff(e) => e.fmt(f),
            Self::TargetDenied => f.write_str("a target of the task's scope is inside the operator's deny ranges or outside its allow-list"),
            Self::PolicyFailed => f.write_str("the task's network policies could not be applied"),
            Self::Changed(text) | Self::Missing(text) => f.write_str(text),
            Self::Other(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for EgressRefusal {}

/// The result of a call refused by `egress_for_scope`. `TargetDenied` and `PolicyFailed` count `kubeclaw_scoped_calls_refused_total`
/// once and carry their fixed model-visible text for every kind of row; the others keep their text (a sandbox row says it was refused).
pub(super) fn egress_refusal_result(
    job_name: &str,
    tool: &ToolManifestRow,
    inv: &ToolInvocation,
    refusal: EgressRefusal,
) -> crate::jobs::JobResult {
    use crate::target_scope_metrics::{record_scoped_refusal, ScopedRefusal};
    let (reason, text) = match &refusal {
        EgressRefusal::TargetDenied => (ScopedRefusal::TargetDenied, crate::turn::SCOPE_TARGET_DENIED_REFUSAL),
        EgressRefusal::PolicyFailed => (ScopedRefusal::PolicyFailed, crate::turn::SCOPE_POLICY_FAILED_REFUSAL),
        _ if tool.sandbox.is_some() => {
            return sandbox_refused(job_name, tool, inv, refusal.into_error(), crate::jobs::SANDBOX_REFUSED)
        }
        // The key is the tool's own name, so the text is safe to show; nothing was created and a new call resolves afresh.
        EgressRefusal::Changed(text) | EgressRefusal::Missing(text) => return crate::jobs::JobResult::Error { exit_code: 1, stderr_tail: text.clone() },
        _ => return tool_job_failed(job_name, tool, inv, refusal.into_error()),
    };
    record_scoped_refusal(reason);
    sandbox_refused(job_name, tool, inv, refusal.into_error(), text)
}

/// The warm-start counterpart of `egress_refusal_result`: when `e` (from `warm_start`) is a scoped refusal of the task's network
/// rules, counts `kubeclaw_scoped_calls_refused_total` once and returns the fixed model-visible text. No pod was created.
pub(crate) fn warm_scope_refusal(e: &anyhow::Error) -> Option<&'static str> {
    use crate::target_scope_metrics::{record_scoped_refusal, ScopedRefusal};
    let (reason, text) = match e.chain().find_map(|c| c.downcast_ref::<EgressRefusal>())? {
        EgressRefusal::TargetDenied => (ScopedRefusal::TargetDenied, crate::turn::SCOPE_TARGET_DENIED_REFUSAL),
        EgressRefusal::PolicyFailed => (ScopedRefusal::PolicyFailed, crate::turn::SCOPE_POLICY_FAILED_REFUSAL),
        _ => return None,
    };
    record_scoped_refusal(reason);
    Some(text)
}

/// What `warm_start` returns when the task's network policy could not be applied (for the fake runner, which has no apiserver).
pub(crate) fn warm_policy_failed() -> anyhow::Error {
    anyhow::Error::new(EgressRefusal::PolicyFailed)
}

impl EgressRefusal {
    pub(crate) fn into_error(self) -> anyhow::Error {
        match self {
            Self::Other(e) => e,
            Self::Changed(text) | Self::Missing(text) => anyhow::anyhow!(text),
            other => anyhow::Error::new(other),
        }
    }
}

impl K8sJobRunner {
    /// What `tool`'s per-call pod runs under. A bound name whose registered image differs is refused here too
    /// (the tool-call gate refuses first; this is the second lock before anything is created). An unscoped call, and a scoped call with
    /// no profile, behave as before. A scoped call with a profile is refused when the gate is off; with it on, the targets are checked
    /// against the deny ranges and the allow-list, the task's policies are ensured, and only then is the pod labelled with the task scope. A failure never
    /// downgrades to an unconfined or profile-labelled pod. `profiles` is the one snapshot the caller took for the whole spawn, so a
    /// reload in the middle of a spawn never mixes two versions of the file. `admitted` is the gate the turn layer admitted the call
    /// under: when the snapshot's gate differs (a reload between admission and spawn), the call is refused before anything exists.
    pub(super) async fn egress_for_scope<'p>(
        &self,
        profiles: &'p crate::egress::EgressProfiles,
        tool: &ToolManifestRow,
        scope: &kubeclaw_broker::ScopeClaim,
        admitted: Option<&crate::egress::EgressGate>,
    ) -> Result<EgressChoice<'p>, EgressRefusal> {
        check_admitted(profiles, tool, admitted)?;
        let Some(profile) = egress_for_unscoped(profiles, tool)? else {
            return Ok(EgressChoice::None);
        };
        let kubeclaw_broker::ScopeClaim::Scoped { root, scope } = scope else {
            return Ok(EgressChoice::Profile(profile));
        };
        if !self.task_policies.enabled {
            let key = egress_key(tool).unwrap_or_default().to_string();
            return Err(EgressRefusal::GateOff(ScopedProfilePod { key }));
        }
        let dns_cluster = profile.dns == crate::egress::DnsMode::Cluster;
        let set = super::scope_policy::build(*root, scope, &self.task_policies.deny, &self.task_policies.allow, dns_cluster)
            .map_err(|refused| {
                let rule = match &refused {
                    super::scope_policy::TargetRefused::Denied(_) => "denied",
                    super::scope_policy::TargetRefused::NotAllowed(_) => "not_allowed",
                };
                tracing::warn!(root = %root, rule, error = %refused, "a scoped call's target is refused by the operator's network ranges");
                EgressRefusal::TargetDenied
            })?;
        if let Err(e) = self.ensure_policies_at(*root, &set, std::time::Instant::now()).await {
            tracing::error!(root = %root, forbidden = super::policy_forbidden(&e), error = ?e, "the task's network policies could not be ensured; the call is refused");
            return Err(EgressRefusal::PolicyFailed);
        }
        Ok(EgressChoice::Scoped { profile, root: *root })
    }
}

/// The admission/spawn consistency check: `admitted` (when known) must equal the gate the spawn's snapshot resolves. Shared with the
/// fake runner, so turn-level tests see the same refusal.
pub(crate) fn check_admitted(
    profiles: &crate::egress::EgressProfiles,
    tool: &ToolManifestRow,
    admitted: Option<&crate::egress::EgressGate>,
) -> Result<(), EgressRefusal> {
    let Some(admitted) = admitted else { return Ok(()) };
    if *admitted == egress_gate_of(profiles, tool) {
        return Ok(());
    }
    let key = egress_key(tool).unwrap_or(&tool.name);
    tracing::warn!(tool = %key, "egress profile changed between admission and spawn: tool call refused");
    Err(EgressRefusal::Changed(crate::egress::changed_message(key)))
}

/// `check_admitted` in the shape a runner returns: the `JobResult` the Kubernetes runner gives a refused call (the changed text for a
/// registry row, the fixed sandbox refusal marker for a sandbox row), or `None` when the gates agree.
pub(crate) fn admitted_refusal(
    profiles: &crate::egress::EgressProfiles,
    tool: &ToolManifestRow,
    admitted: Option<&crate::egress::EgressGate>,
) -> Option<crate::jobs::JobResult> {
    let refusal = check_admitted(profiles, tool, admitted).err()?;
    let stderr_tail = match refusal {
        _ if tool.sandbox.is_some() => crate::jobs::SANDBOX_REFUSED.to_string(),
        other => other.to_string(),
    };
    Some(crate::jobs::JobResult::Error { exit_code: 1, stderr_tail })
}

fn egress_for_unscoped<'p>(
    profiles: &'p crate::egress::EgressProfiles,
    tool: &ToolManifestRow,
) -> Result<Option<&'p crate::egress::Profile>, EgressRefusal> {
    // A sandbox row never applies a profile unless `network: profile`, which then REQUIRES a binding under
    // `sandbox:<name>`; a registry tool requires one when it declares `network: "profile"`.
    let Some(key) = egress_key(tool) else { return Ok(None) };
    match profiles.resolve(key, &tool.image) {
        crate::egress::Resolution::None if tool.sandbox.is_some() => Err(EgressRefusal::Other(anyhow::anyhow!(
            "sandbox '{}' has network: profile but no egress profile binds '{key}'",
            tool.sandbox.as_ref().map_or("", |s| s.name.as_str())
        ))),
        crate::egress::Resolution::None if requires_profile(tool) => {
            tracing::warn!(tool = %key, "a tool that declares network: profile has no egress profile binding at spawn: tool call refused");
            Err(EgressRefusal::Missing(crate::egress::unbound_message(key)))
        }
        crate::egress::Resolution::None => Ok(None),
        crate::egress::Resolution::Bound(p) => Ok(Some(p)),
        crate::egress::Resolution::ImageMismatch(p) => {
            tracing::warn!(tool = %key, profile = %p.name, "egress profile image mismatch at spawn");
            Err(EgressRefusal::Other(anyhow::anyhow!(crate::egress::mismatch_message(key, &p.name))))
        }
    }
}

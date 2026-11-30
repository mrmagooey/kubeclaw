//! Egress profiles: the pod- and container-level changes a bound profile makes, and the egress gate.

use super::*;

/// P6: the pod- and container-level changes of a bound profile. The init container, the user, seccomp, the read-only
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

/// S6: a sandbox row with `network: none` gets no broker token, no token Secret and no workload label.
pub(super) fn sandbox_no_network(tool: &ToolManifestRow) -> bool {
    tool.sandbox
        .as_ref()
        .is_some_and(|s| s.network == crate::jobs::SandboxNetwork::None)
}

/// S6/S18: the name an egress profile binding is resolved under, or `None` when no profile may apply. A registry tool resolves
/// by its own name; a sandbox row only for `network: profile`, by `sandbox:<name>` (never by the row name `sandbox-<name>`).
pub(super) fn egress_key(tool: &ToolManifestRow) -> Option<&str> {
    match &tool.sandbox {
        None => Some(&tool.name),
        Some(s) if s.network == crate::jobs::SandboxNetwork::Profile => Some(&s.egress_name),
        Some(_) => None,
    }
}

/// P9 + S6: the egress gate of a row, shared by the real and the fake runner.
pub(crate) fn egress_gate_of(profiles: &crate::egress::EgressProfiles, tool: &ToolManifestRow) -> crate::egress::EgressGate {
    match egress_key(tool) {
        Some(k) => profiles.gate(k, &tool.image),
        None => crate::egress::EgressGate::Unbound,
    }
}

impl K8sJobRunner {
    /// P4/P9: the profile `tool`'s Job runs under. A bound name whose registered image differs is refused here too (the
    /// tool-call gate refuses first; this is the second lock before anything is created).
    pub(super) fn egress_for(&self, tool: &ToolManifestRow) -> anyhow::Result<Option<&crate::egress::Profile>> {
        // S6/S18: a sandbox row never applies a profile unless `network: profile`, which then REQUIRES a binding under
        // `sandbox:<name>`.
        let Some(key) = egress_key(tool) else { return Ok(None) };
        match self.egress.resolve(key, &tool.image) {
            crate::egress::Resolution::None if tool.sandbox.is_some() => anyhow::bail!(
                "sandbox '{}' has network: profile but no egress profile binds '{key}'",
                tool.sandbox.as_ref().map_or("", |s| s.name.as_str())
            ),
            crate::egress::Resolution::None => Ok(None),
            crate::egress::Resolution::Bound(p) => Ok(Some(p)),
            crate::egress::Resolution::ImageMismatch(p) => {
                tracing::warn!(tool = %key, profile = %p.name, "egress profile image mismatch at spawn");
                anyhow::bail!(crate::egress::mismatch_message(key, &p.name))
            }
        }
    }
}

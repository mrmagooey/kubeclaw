//! Docs gate for multi-tenancy as one install per tenant (scenario 8, `docs/specs/2026-12-03-v2-multi-install.md`): the INSTALL section, the scenario row,
//! risks 462-468, the reworded 451, the changelog entry and the I3 erratum. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_scenario_status, read_norm, read_raw,
};

#[test]
fn install_has_the_section_before_the_upgrade_notes() {
    let raw = read_raw("docs/INSTALL.md");
    assert_heading(
        "docs/INSTALL.md",
        &raw,
        "## Several installs in one cluster (one install per tenant)",
    );
    let at = raw
        .find("## Several installs in one cluster (one install per tenant)")
        .unwrap();
    let next = raw
        .find("## Upgrade notes: verifier ordering, admin OIDC and the startup probe")
        .unwrap();
    assert!(at < next, "the section is out of place");
    assert!(
        raw.contains("(#several-installs-in-one-cluster-one-install-per-tenant)"),
        "the Contents has no entry for the section"
    );
}

#[test]
fn install_states_the_procedure_the_isolation_and_the_caveats() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "`install-network.yaml`",
            "`kubeclaw-install-network`",
            "`KUBECLAW_SECRETS_NAMESPACE`",
            "`KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`",
            "`deploy/reference/deployer`",
            "**The prefix rule:**",
            "**This needs a CNI that enforces NetworkPolicy**",
            "**The capability-namespace label is not per install.**",
            "`kubeclaw-tenants`",
            "`MULTI_E2E_OK`",
            "helm install tenant-a charts/kubeclaw -n tenant-a --create-namespace",
            "first-segment rename",
            "`kubeclaw.io/role: capability`",
            "`deploy/reference/admin-bootstrap.sh --secret-namespaces <dir>`",
            "the five cluster-scoped objects are removed",
            "delete the old `kubeclaw-broker-dns`",
        ],
    );
    assert_absent(
        "docs/INSTALL.md",
        &doc,
        &["The broker has no ingress policy"],
    );
}

#[test]
fn the_scenario_row_is_present_and_the_project_state_has_risks_462_to_468() {
    assert_scenario_status("Multi-tenancy", "present");
    for n in 462..=468 {
        assert_risk_exists(n);
    }
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "**The capability-namespace label is not per install.**",
            "**Shared nodes, CNI, kube-dns, API server, image registry and cluster admins.**",
            "**Per-install overhead.**",
            "**NetworkPolicy enforcement depends on the CNI.**",
            "**The namespace-prefix collision hazard.**",
            "**Tenancy exists between installs, never within one.**",
            "**A tenant overlay is a copy and the two DNS IPs are unchecked.**",
            "**The chart is the base install of one release per namespace, and `helm upgrade` reverts in-place edits.**",
            "One release per namespace: several releases can share a cluster",
            "**Multi-tenancy: one install per tenant (scenario 8)**",
            "highest accepted risk 468 (next is 469",
            "`MULTI_E2E_OK`",
            "narrowed by scenario 8",
        ],
    );
}

#[test]
fn the_changelog_and_the_erratum_record_it() {
    assert_changelog_mentions(&[
        "Multi-tenancy: one install per tenant, several per cluster",
        "`KUBECLAW_SECRETS_NAMESPACE`",
        "`KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`",
        "`broker-ingress`",
        "`restricted-dns-ingress`",
        "`kubeclaw-install-network`",
        "`deploy/reference/deployer/deployer-rbac.yaml`",
    ]);
    let spec = read_norm("docs/specs/2026-09-27-v2-install.md");
    assert_mentions(
        "install spec",
        &spec,
        &[
            "**Erratum (scenario 8).**",
            "docs/specs/2026-12-03-v2-multi-install.md",
            "not as `nameSuffix`",
        ],
    );
    let arch = read_norm("docs/specs/2026-09-12-v2-architecture-design.md");
    assert_mentions(
        "architecture design",
        &arch,
        &["**erratum (scenario 8):** several installs"],
    );
}

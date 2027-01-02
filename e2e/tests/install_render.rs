// Renders deploy/overlays/production with `kubectl kustomize` -- no
// cluster needed (spec §4's "unit" level: there is no Rust unit for
// manifests, so this is that level's stand-in). Also renders
// e2e/manifests as a positive control (the fixture objects it expects
// ARE present there).
use std::collections::BTreeMap;
mod support;

use support::kustomize;

use kubeclaw_broker::Catalog;

/// A render directory name no other test in this process (or another process) shares: tests run on parallel threads
/// of one process, so the pid alone is not unique and a same-named directory would be deleted by a sibling's cleanup.
fn unique_render_id(name: &str) -> String {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("render-{name}-{}-{seq}", std::process::id())
}

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

#[test]
fn production_overlay_names_no_e2e_image_tag() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        !rendered.contains(":e2e"),
        "found an :e2e image tag in the production render"
    );
}

#[test]
fn positive_control_e2e_manifests_still_names_the_e2e_image_tag() {
    // Positive control for the check above: it isn't vacuous because
    // deploy/base's images literally carry `:e2e` and e2e/manifests
    // doesn't override `images:` -- so the e2e render must still show it.
    let rendered = kustomize("e2e/manifests");
    assert!(
        rendered.contains(":e2e"),
        "expected the base's :e2e image tag in the e2e render"
    );
}

#[test]
fn production_overlay_uses_ifnotpresent_not_never() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        !rendered.contains("imagePullPolicy: Never"),
        "found imagePullPolicy: Never in the production render"
    );
    assert!(
        rendered.contains("imagePullPolicy: IfNotPresent"),
        "expected imagePullPolicy: IfNotPresent in the production render"
    );
}

#[test]
fn positive_control_e2e_manifests_still_uses_never_pull_policy() {
    // Positive control for the check above: it isn't vacuous because
    // deploy/base carries `imagePullPolicy: Never` unconditionally and
    // e2e/manifests doesn't patch it away -- so the e2e render must still
    // show it.
    let rendered = kustomize("e2e/manifests");
    assert!(
        rendered.contains("imagePullPolicy: Never"),
        "expected imagePullPolicy: Never in the e2e render"
    );
}

#[test]
fn production_overlay_carries_no_fixture_kind_or_name() {
    let rendered = kustomize("deploy/overlays/production");
    for needle in [
        "fake-llm",
        "name: dex",
        "name: conduit",
        "name: echo-upstream",
        "fake-public-dns",
    ] {
        assert!(
            !rendered.contains(needle),
            "found fixture marker {needle:?} in the production render"
        );
    }
}

#[test]
fn production_overlay_mounts_a_pvc_for_postgres_not_an_emptydir() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        rendered.contains("claimName: postgres-data"),
        "expected postgres's volume to carry claimName: postgres-data in the production render"
    );
    // #103 adds emptyDir scratch volumes (/var/run/postgresql, /tmp) for the read-only root; only the `data` volume matters here.
    let pg = deployment_doc(&rendered, "postgres");
    assert!(
        pg.contains(
            "- name: data\n        persistentVolumeClaim:\n          claimName: postgres-data"
        ),
        "postgres's data volume is not the PVC in the production render:\n{pg}"
    );
}

#[test]
fn production_namespace_has_no_e2e_label() {
    // Carried review requirement: deploy/base/namespace.yaml no longer
    // carries kubeclaw.io/e2e (moved to a patch in e2e/manifests/
    // kustomization.yaml) -- the production render must never see it.
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        !rendered.contains("kubeclaw.io/e2e"),
        "found the e2e-only kubeclaw.io/e2e namespace label in the production render"
    );
}

#[test]
fn positive_control_e2e_namespace_still_carries_the_e2e_label() {
    // Positive control for the assertion above: the label still exists
    // where it belongs (patched onto the Namespace by e2e/manifests/
    // kustomization.yaml), so the absence check above isn't passing
    // vacuously because the label was deleted outright.
    let rendered = kustomize("e2e/manifests");
    assert!(
        rendered.contains("kubeclaw.io/e2e"),
        "e2e overlay must still carry its own namespace label"
    );
}

#[test]
fn every_tier_deployment_is_selected_by_the_shared_workload_egress_policy() {
    // Every Deployment carrying kubeclaw.io/tier must be selected by
    // kubeclaw-workload-egress (spec §4). In this overlay only the
    // reference channel/capability Deployments carry that label, and
    // none of them ship here (I6 has no fixture/reference resources) --
    // so this asserts the NEGATIVE space is also correct: no orphaned
    // tier label exists that kubeclaw-workload-egress wouldn't select.
    //
    // Checked per rendered document (split on the "---" kustomize uses
    // between objects), not as a whole-file substring search: the
    // kubeclaw-workload-t1-egress NetworkPolicy's own podSelector
    // legitimately names `kubeclaw.io/tier: t1` in its matchLabels
    // unconditionally (deploy/base/networkpolicy.yaml) -- that is the
    // selector doing its job, not a Deployment carrying the label, and a
    // whole-file search would flag it as a false positive every time.
    let rendered = kustomize("deploy/overlays/production");
    let has_workload_egress = rendered.contains("name: kubeclaw-workload-egress");
    assert!(
        has_workload_egress,
        "kubeclaw-workload-egress must always ship"
    );
    for doc in rendered.split("\n---") {
        if doc.contains("kind: Deployment") && doc.contains("kubeclaw.io/tier") {
            panic!("a Deployment in this overlay carries kubeclaw.io/tier; verify it is selected by kubeclaw-workload-egress before allowing this assertion to pass silently:\n{doc}");
        }
    }
}

#[test]
fn the_coordinator_runs_one_replica_and_is_replaced_by_recreate_never_a_rolling_update() {
    // G5a risk 169: the turn queue and cancel registry are in coordinator memory, so a rolling
    // update (new pod up before the old one stops) would briefly run two coordinators.
    for overlay in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(overlay);
        let doc = rendered
            .split("\n---")
            .find(|d| d.contains("kind: Deployment") && d.contains("\n  name: coordinator\n"))
            .unwrap_or_else(|| panic!("no coordinator Deployment in the {overlay} render"));
        assert!(
            doc.contains("\n  replicas: 1\n"),
            "{overlay}: the coordinator must stay at one replica:\n{doc}"
        );
        assert!(
            doc.contains("\n  strategy:\n    type: Recreate\n"),
            "{overlay}: the coordinator Deployment must use strategy Recreate:\n{doc}"
        );
    }
}

// --- Label-selector matching for the guard below ---------------------
//
// Just enough hand-rolled YAML parsing for the fixed shape `kubectl
// kustomize` actually emits (2-space indent, alphabetised keys) -- no
// YAML crate: this repo's manifests only ever use flat `matchLabels`
// string maps and a flat `policyTypes` string list, so a parser for the
// general case would be paying for generality nothing here needs.

/// Parses a flat `key: value` block (a `matchLabels` map or a pod
/// template's `labels` map) starting right after its own header line,
/// stopping at the first line that isn't indented exactly `indent`
/// spaces (i.e. the block ended).
fn parse_labels_block(text: &str, indent: usize) -> BTreeMap<String, String> {
    let prefix = " ".repeat(indent);
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if !line.starts_with(&prefix) {
            break;
        }
        let rest = &line[indent..];
        if rest.starts_with(' ') {
            // Nested deeper than a flat map -- not a shape this repo's
            // manifests produce; skip rather than misparse.
            continue;
        }
        match rest.split_once(':') {
            Some((k, v)) => {
                map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
            }
            None => break,
        }
    }
    map
}

/// A Deployment's or Job's own pod template labels (`spec.template.
/// metadata.labels`) -- what a NetworkPolicy's `podSelector` actually
/// matches against, not the object's own `metadata.labels`.
fn pod_template_labels(doc: &str) -> Option<BTreeMap<String, String>> {
    let marker = "\n  template:\n    metadata:\n      labels:\n";
    doc.find(marker)
        .map(|idx| parse_labels_block(&doc[idx + marker.len()..], 8))
}

/// The object's own top-level `metadata.name` (2-space indent -- a Job's
/// container/env `name:` fields are indented deeper, so this can't
/// mismatch them).
fn top_level_name(doc: &str) -> &str {
    doc.lines()
        .find(|l| l.starts_with("  name: "))
        .map(|l| l["  name: ".len()..].trim())
        .unwrap_or("<unknown>")
}

/// The raw text of a `podSelector`'s own body (everything indented >= 4
/// spaces immediately after the `  podSelector:\n` header, up to the
/// first line indented less than that -- i.e. the next sibling key of
/// `spec`). `None` if there is no multi-line `podSelector:` header at
/// all (covers both a genuinely absent `podSelector` and the single-line
/// `podSelector: {}` form, both handled by the caller).
fn podselector_block(doc: &str) -> Option<&str> {
    let header = "\n  podSelector:\n";
    let start = doc.find(header)? + header.len();
    let rest = &doc[start..];
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches('\n').starts_with("    ") {
            end += line.len();
        } else {
            break;
        }
    }
    Some(&rest[..end])
}

/// The top-level keys directly inside a `podSelector` body (`matchLabels`,
/// `matchExpressions`, ...) -- i.e. lines indented exactly 4 spaces whose
/// first non-space character is alphabetic, which excludes `matchExpressions`'s
/// own `- key: ...`/`  operator: ...` list-item lines (indented 4+ spaces
/// but starting with `-` or a further-nested space).
fn podselector_top_level_keys(block: &str) -> Vec<&str> {
    block
        .lines()
        .filter(|l| l.len() > 4 && l.starts_with("    ") && l.as_bytes()[4].is_ascii_alphabetic())
        .filter_map(|l| l[4..].split_once(':').map(|(k, _)| k))
        .collect()
}

/// A NetworkPolicy's own `podSelector.matchLabels` (empty map if the
/// selector is absent or the literal `{}` -- both mean "matches every
/// pod in the namespace", the same semantics an empty selector has in
/// Kubernetes), but only if its `policyTypes` includes `Egress`.
///
/// PANICS if `podSelector` contains anything other than a flat
/// `matchLabels` map (a `matchExpressions` clause, alone or combined
/// with `matchLabels`, or any other key) -- this guard's entire job is
/// "assert every workload's egress is actually restricted", so silently
/// treating a selector shape it can't evaluate as "matches everything"
/// would let a policy be credited with coverage it doesn't really
/// provide. Fail closed instead: extend this matcher if a real
/// `matchExpressions` policy is ever needed.
fn networkpolicy_egress_selector(doc: &str) -> Option<BTreeMap<String, String>> {
    let types_marker = "\n  policyTypes:\n";
    let has_egress = doc
        .find(types_marker)
        .map(|idx| {
            doc[idx + types_marker.len()..]
                .lines()
                .take_while(|l| l.starts_with("  - "))
                .any(|l| l["  - ".len()..].trim() == "Egress")
        })
        .unwrap_or(false);
    if !has_egress {
        return None;
    }

    let name = top_level_name(doc);
    if doc.contains("\n  podSelector: {}\n") {
        return Some(BTreeMap::new());
    }
    let selector = match podselector_block(doc) {
        None => BTreeMap::new(), // no "podSelector:" header at all -- absent, matches every pod
        Some(block) => match podselector_top_level_keys(block).as_slice() {
            [] => BTreeMap::new(),
            ["matchLabels"] => {
                let ml_marker = "    matchLabels:\n";
                let idx = block
                    .find(ml_marker)
                    .expect("matchLabels key found by podselector_top_level_keys but marker missing");
                parse_labels_block(&block[idx + ml_marker.len()..], 6)
            }
            other => panic!(
                "{name:?}'s podSelector uses {other:?} -- selector shape not supported by this guard, extend the matcher (this guard only understands a flat matchLabels map or an empty selector)"
            ),
        },
    };
    Some(selector)
}

/// The object's own top-level `kind` (the very first `kind: X` line with
/// no leading indentation -- distinct from the many indented `kind:`
/// fields inside RBAC `roleRef`/`subjects` entries).
fn doc_kind(doc: &str) -> Option<&str> {
    doc.lines().find_map(|l| l.strip_prefix("kind: "))
}

/// A CronJob's pod template lives one level deeper than every other
/// workload kind: `spec.jobTemplate.spec.template.metadata.labels`.
fn cronjob_pod_template_labels(doc: &str) -> Option<BTreeMap<String, String>> {
    let marker =
        "\n  jobTemplate:\n    spec:\n      template:\n        metadata:\n          labels:\n";
    doc.find(marker)
        .map(|idx| parse_labels_block(&doc[idx + marker.len()..], 12))
}

/// A bare Pod has no `template` wrapper at all -- its own top-level
/// `metadata.labels` ARE its pod labels for selector-matching purposes.
fn bare_pod_labels(doc: &str) -> Option<BTreeMap<String, String>> {
    let marker = "\nmetadata:\n  labels:\n";
    doc.find(marker)
        .map(|idx| parse_labels_block(&doc[idx + marker.len()..], 4))
}

/// Kinds whose pod template lives at the standard `spec.template.
/// metadata.labels` -- the exact shape `pod_template_labels` parses.
const TOP_LEVEL_TEMPLATE_KINDS: &[&str] = &[
    "Deployment",
    "StatefulSet",
    "DaemonSet",
    "Job",
    "ReplicaSet",
];

#[cfg(test)]
mod selector_matcher_unit_tests {
    use super::*;

    fn np_doc(podselector_block: &str) -> String {
        format!(
            "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: unit-test-np\nspec:\n{podselector_block}\n  policyTypes:\n  - Egress"
        )
    }

    #[test]
    fn empty_podselector_matches_every_pod() {
        let doc = np_doc("  podSelector: {}");
        let selector = networkpolicy_egress_selector(&doc).expect("Egress policy");
        assert!(selector.is_empty());
        let pod_labels = BTreeMap::from([("app".to_string(), "anything".to_string())]);
        assert!(selector_matches(&selector, &pod_labels));
    }

    #[test]
    fn matchlabels_subset_matches_and_non_subset_does_not() {
        let doc = np_doc("  podSelector:\n    matchLabels:\n      app: restricted-dns");
        let selector = networkpolicy_egress_selector(&doc).expect("Egress policy");
        let matching = BTreeMap::from([("app".to_string(), "restricted-dns".to_string())]);
        assert!(selector_matches(&selector, &matching));
        let non_matching = BTreeMap::from([("app".to_string(), "broker".to_string())]);
        assert!(!selector_matches(&selector, &non_matching));
    }

    #[test]
    #[should_panic(expected = "selector shape not supported")]
    fn matchexpressions_only_panics() {
        let doc =
            np_doc("  podSelector:\n    matchExpressions:\n    - key: foo\n      operator: Exists");
        networkpolicy_egress_selector(&doc);
    }

    #[test]
    #[should_panic(expected = "selector shape not supported")]
    fn matchexpressions_combined_with_matchlabels_panics() {
        let doc = np_doc(
            "  podSelector:\n    matchExpressions:\n    - key: foo\n      operator: Exists\n    matchLabels:\n      app: bar",
        );
        networkpolicy_egress_selector(&doc);
    }
}

/// Kubernetes `podSelector.matchLabels` semantics: every key in the
/// selector must be present in the pod's labels with the same value. An
/// empty selector matches every pod.
fn selector_matches(
    selector: &BTreeMap<String, String>,
    pod_labels: &BTreeMap<String, String>,
) -> bool {
    selector.iter().all(|(k, v)| pod_labels.get(k) == Some(v))
}

#[test]
fn every_workload_is_selected_by_an_egress_networkpolicy() {
    // Architecture spec §3.1 / PROJECT-STATE §1 idea 1: "A pod matched
    // by no policy has unrestricted egress in Kubernetes ... always
    // verify with kubectl get netpol." This is that verification,
    // automated: every pod-template-bearing workload in both renders
    // must be selected (podSelector.matchLabels is a subset of its pod
    // labels) by at least one NetworkPolicy carrying Egress in
    // policyTypes -- regardless of what that policy actually allows.
    // Positive control: mutation-checked by temporarily deleting
    // restricted-dns-egress (deploy/base/restricted-dns.yaml) and
    // confirming this test fails -- see the gap-closure report for the
    // observed failure text.
    //
    // Fail closed on the workload side too, not just the selector side
    // (networkpolicy_egress_selector's own doc comment): every kind that
    // carries a pod template is handled explicitly below
    // (Deployment/StatefulSet/DaemonSet/Job/ReplicaSet, CronJob, bare
    // Pod); any OTHER kind that turns out to carry a pod spec
    // (`containers:`) panics rather than being silently skipped, so a
    // future controller kind can't slip past this guard unnoticed.
    //
    // Fixture exemption: these e2e-only Deployments
    // (e2e/manifests/{echo-upstream,fake-llm,fake-public-dns,vault}.yaml; vault is
    // the secret-backends dev Vault, an external secret store in production)
    // stand in for systems that are off-cluster in production (an HTTP
    // upstream, the LLM vendor, the public DNS resolver) -- they were
    // never part of this repo's in-cluster pod trust-tier model
    // (architecture spec §3). They do carry an `app: <own name>` label
    // (checked directly against their manifests) -- the actual reason
    // they're exempt is that no NetworkPolicy's podSelector names that
    // particular `app` value, not that they lack labels altogether.
    // Reported, not silently exempted-and-forgotten: see the gap-closure
    // report.
    const E2E_EXTERNAL_FIXTURES: &[&str] =
        &["echo-upstream", "fake-llm", "fake-public-dns", "vault"];

    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        // Both renders are single-namespace (production -> kubeclaw,
        // e2e -> kubeclaw-e2e), so comparing labels alone without also
        // checking metadata.namespace can't produce a false
        // cross-namespace match here -- selector_matches has no
        // namespace check and relies on that.
        let egress_selectors: Vec<BTreeMap<String, String>> = rendered
            .split("\n---")
            .filter(|doc| doc.contains("kind: NetworkPolicy"))
            .filter_map(networkpolicy_egress_selector)
            .collect();
        assert!(
            !egress_selectors.is_empty(),
            "{path}: expected at least one Egress NetworkPolicy to exist at all"
        );

        for doc in rendered.split("\n---") {
            let Some(kind) = doc_kind(doc) else {
                continue;
            };
            let name = top_level_name(doc);
            let pod_labels = if TOP_LEVEL_TEMPLATE_KINDS.contains(&kind) {
                Some(pod_template_labels(doc).unwrap_or_else(|| {
                    panic!("{path}: {kind} {name:?}: expected spec.template.metadata.labels, found none")
                }))
            } else if kind == "CronJob" {
                Some(cronjob_pod_template_labels(doc).unwrap_or_else(|| {
                    panic!("{path}: CronJob {name:?}: expected spec.jobTemplate.spec.template.metadata.labels, found none")
                }))
            } else if kind == "Pod" {
                Some(bare_pod_labels(doc).unwrap_or_else(|| {
                    panic!("{path}: Pod {name:?}: expected metadata.labels, found none")
                }))
            } else if doc.contains("containers:") {
                panic!(
                    "{path}: {kind:?} {name:?} carries a pod spec (containers:) but is not a workload kind this guard knows how to check -- extend TOP_LEVEL_TEMPLATE_KINDS or add a case for it before this can be silently certified as covered"
                );
            } else {
                None
            };
            let Some(pod_labels) = pod_labels else {
                continue;
            };
            if E2E_EXTERNAL_FIXTURES.contains(&name) {
                continue;
            }
            let selected = egress_selectors
                .iter()
                .any(|sel| selector_matches(sel, &pod_labels));
            assert!(
                selected,
                "{path}: {kind} {name:?} (pod labels {pod_labels:?}) is not selected by any NetworkPolicy with Egress in policyTypes -- Kubernetes semantics leave its egress completely unrestricted"
            );
        }
    }
}

#[test]
fn the_brokers_nameserver_is_broker_dns_and_no_other_workload_points_at_it() {
    let rendered = kustomize("deploy/overlays/production");
    // broker-dns's pinned IP (spec delta #1) named as a nameservers list
    // entry ("- 10.96.0.54"), not merely present anywhere in the render --
    // the Service that pins the IP also carries a `clusterIP:
    // 10.96.0.54` field unconditionally, which is not itself a pod's
    // dnsConfig and must not be counted as one.
    assert!(
        rendered.contains("- 10.96.0.54"),
        "broker's dnsConfig must name broker-dns's pinned IP"
    );
    let occurrences = rendered.matches("- 10.96.0.54").count();
    assert_eq!(
        occurrences, 1,
        "10.96.0.54 (broker-dns) must be named by exactly one pod's dnsConfig"
    );
}

#[test]
fn the_base_renders_into_a_namespace_other_than_kubeclaw_e2e_with_no_stray_string() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        rendered.contains("namespace: kubeclaw"),
        "expected the production render's objects to carry namespace: kubeclaw"
    );
    assert!(
        !rendered.contains("kubeclaw-e2e"),
        "found the literal string 'kubeclaw-e2e' in the production render -- spec delta #5's RBAC-subject-namespace bug class"
    );
}

#[test]
fn positive_control_e2e_manifests_still_carries_every_fixture() {
    let rendered = kustomize("e2e/manifests");
    for needle in [
        "fake-llm",
        "name: dex",
        "name: conduit",
        "echo-upstream",
        "fake-public-dns",
    ] {
        assert!(
            rendered.contains(needle),
            "expected fixture marker {needle:?} in the e2e render"
        );
    }
}

#[test]
fn production_and_e2e_broker_dns_corefiles_differ_only_in_the_forward_line() {
    let prod = kustomize("deploy/overlays/production");
    let e2e = kustomize("e2e/manifests");
    let extract_corefile = |rendered: &str| -> String {
        let start = rendered
            .find("Corefile: |")
            .expect("broker-dns-corefile ConfigMap present");
        let after = &rendered[start..];
        // Bounded by the next unindented "kind:" line, not the next "---"
        // document separator: the latter would also swallow this
        // ConfigMap's own trailing `metadata.name`/`metadata.namespace`
        // lines, which legitimately differ between overlays (kubeclaw vs
        // kubeclaw-e2e) for reasons unrelated to the Corefile itself.
        let end = after.find("\nkind:").unwrap_or(after.len());
        after[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("forward ."))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        extract_corefile(&prod),
        extract_corefile(&e2e),
        "broker-dns's Corefile must differ from production's only in the forward line"
    );
}

/// Extracts the `broker-catalog` ConfigMap's `catalog.json` block-scalar
/// body out of a `kustomize`-rendered manifest set, using the same
/// find-the-next-`kind:`-line bound `production_and_e2e_broker_dns_corefiles_differ_only_in_the_forward_line`
/// already relies on above -- no YAML parser needed, since a JSON blob is
/// whitespace-insensitive and `kustomize` never reformats a literal block
/// scalar's own text.
fn extract_catalog_json(rendered: &str) -> serde_json::Value {
    let start = rendered
        .find("catalog.json: |")
        .expect("broker-catalog ConfigMap present");
    let after = &rendered[start + "catalog.json: |".len()..];
    let end = after.find("\nkind:").unwrap_or(after.len());
    serde_json::from_str(&after[..end]).expect("catalog.json block must be valid JSON")
}

// D3 (docs/specs/2026-09-30-v2-broker-websocket.md §Tests E2E): a
// pure-file-content check (no cluster needed, same category as every
// other `install_render.rs` test) that the `ws-echo` entry Task 5 added
// to e2e/manifests/broker-catalog-patch.yaml is not just well-formed YAML
// (kustomize would render garbage JSON text just as happily) but a real,
// schema-valid catalog `kubeclaw_broker::Catalog::from_json` -- the exact
// constructor the shipped broker binary calls on its own mounted
// `catalog.json` at start-up (crates/broker/src/catalog.rs) -- actually
// accepts, with `websocket` opted in.
#[test]
fn e2e_catalog_patch_ws_echo_entry_is_schema_valid_and_opted_in() {
    let rendered = kustomize("e2e/manifests");
    let json = extract_catalog_json(&rendered);
    let catalog = Catalog::from_json(&json)
        .expect("e2e/manifests/broker-catalog-patch.yaml's catalog.json must pass the real broker schema validation");

    let ws_echo = catalog
        .entries
        .iter()
        .find(|e| e.id == "ws-echo")
        .expect("ws-echo entry must be present in the e2e catalog");
    assert!(
        ws_echo.websocket,
        "ws-echo must opt into websocket: true, got {ws_echo:?}"
    );

    // Positive control: an ordinary, pre-existing Host entry in the SAME
    // catalog is NOT opted in -- proving the assertion above is reading a
    // real per-entry field, not a `Catalog::from_json` default that makes
    // every entry look opted-in regardless of its actual JSON.
    let anthropic = catalog
        .entries
        .iter()
        .find(|e| e.id == "anthropic")
        .expect("anthropic entry must be present in the e2e catalog");
    assert!(
        !anthropic.websocket,
        "anthropic must NOT be websocket-opted-in, got {anthropic:?}"
    );
}

// D3 W16: `test-support` is a real cargo feature, off by default -- the
// ONLY way it could reach a shipped binary is an explicit `--features
// test-support` on the build command that produces it. Neither
// Dockerfile passes any `--features` flag today; this guard keeps that
// true. A pure file-content check, like every other test in this file
// that doesn't render a manifest -- no cluster needed.
#[test]
fn broker_and_coordinator_dockerfiles_never_pass_cargo_build_features() {
    for dockerfile in ["crates/broker/Dockerfile", "crates/coordinator/Dockerfile"] {
        let path = repo_root().join(dockerfile);
        let contents =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {dockerfile}: {e}"));
        // `.find()`'s own diagnostic-only match: names the build line in
        // the panic message, but is NOT what the assertion below gates
        // on -- a `.lines().find()` check would only ever see the FIRST
        // matching line, silently missing a backslash-continued
        // multi-line `RUN` (the flag would land on a later line) or a
        // second `cargo build` invocation later in the file. Neither
        // Dockerfile has a legitimate reason for `--features` to appear
        // ANYWHERE, so the real gate is a whole-file substring check.
        let build_line = contents
            .lines()
            .find(|l| l.contains("cargo build"))
            .unwrap_or_else(|| panic!("{dockerfile} has no `cargo build` line to check"));
        assert!(
            !contents.contains("--features"),
            "{dockerfile}'s build command must never pass --features, or test-support \
             (or any other test-only feature) could reach the shipped binary; got: {build_line}"
        );
    }
}

/// A14 (docs/specs/2026-09-30-v2-tool-attachments.md): extracts the
/// coordinator Deployment's own `image:` value and the
/// `KUBECLAW_WORKSPACE_INIT_IMAGE` env var's `value:` from one rendered
/// multi-document YAML string, by locating the `kind: Deployment` /
/// `name: coordinator` document and scanning its lines -- matches this
/// file's existing no-YAML-parser, string-based convention.
/// `.trim_matches('"')` on both: confirmed against a real
/// `kubectl kustomize` render that neither value is actually quoted
/// today, but stripped defensively anyway (same reasoning
/// `parse_labels_block` above already applies to a matchLabels value) so
/// a future kustomize emitter change that starts quoting a value
/// containing `:` can't silently break this guard.
fn coordinator_image_and_workspace_init_image(rendered: &str) -> (String, String) {
    let doc = rendered
        .split("\n---")
        .find(|d| d.contains("kind: Deployment") && d.contains("name: coordinator"))
        .expect("rendered output must contain the coordinator Deployment");
    let image = doc
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("image: "))
        .expect("coordinator container must declare an image")
        .trim()
        .trim_matches('"')
        .to_string();
    let mut lines = doc.lines();
    let env_value = loop {
        let line = lines
            .next()
            .expect("KUBECLAW_WORKSPACE_INIT_IMAGE env var must be present");
        if line.trim() == "- name: KUBECLAW_WORKSPACE_INIT_IMAGE" {
            let value_line = lines.next().expect("env var must have a value line");
            break value_line
                .trim_start()
                .strip_prefix("value: ")
                .expect("expected a literal value, not a valueFrom")
                .trim()
                .trim_matches('"')
                .to_string();
        }
    };
    (image, env_value)
}

#[test]
fn production_overlay_keeps_the_workspace_init_image_equal_to_the_coordinator_image() {
    let rendered = kustomize("deploy/overlays/production");
    let (image, env_value) = coordinator_image_and_workspace_init_image(&rendered);
    assert_eq!(
        image, env_value,
        "KUBECLAW_WORKSPACE_INIT_IMAGE must equal the coordinator container's own image in production"
    );
}

#[test]
fn e2e_manifests_keeps_the_workspace_init_image_equal_to_the_coordinator_image() {
    let rendered = kustomize("e2e/manifests");
    let (image, env_value) = coordinator_image_and_workspace_init_image(&rendered);
    assert_eq!(image, env_value);
}

#[test]
fn positive_control_the_build_line_check_itself_can_fail() {
    // Proves the assertion above isn't vacuous: a build line that DOES
    // contain --features is correctly flagged.
    let build_line = "RUN cargo build --release -p kubeclaw-broker --features test-support";
    assert!(build_line.contains("--features"));
}

// ---- workload gateway (docs/specs/2026-10-02-v2-capability-composition.md §4.4/§4.5) ----

fn policy_doc<'a>(rendered: &'a str, name: &str) -> &'a str {
    rendered
        .split("\n---")
        .find(|d| d.contains("kind: NetworkPolicy") && top_level_name(d) == name)
        .unwrap_or_else(|| panic!("NetworkPolicy {name:?} not rendered"))
}

/// The rule texts under `spec.<key>:` (`ingress`/`egress`), in order. A rule starts
/// at a `  - ` line (kustomize emits lists at the key's own indent); the section
/// ends at the next 2-space-indented sibling key.
fn rules(doc: &str, key: &str) -> Vec<String> {
    let marker = format!("\n  {key}:\n");
    let start = doc.find(&marker).unwrap_or_else(|| panic!("no spec.{key}")) + marker.len();
    let mut out: Vec<String> = Vec::new();
    for line in doc[start..].lines() {
        if line.starts_with("  ") && !line.starts_with("  - ") && !line.starts_with("   ") {
            break; // a sibling key such as `  podSelector:`
        }
        if line.starts_with("  - ") {
            out.push(String::new());
        }
        if let Some(last) = out.last_mut() {
            last.push_str(line);
            last.push('\n');
        }
    }
    out
}

#[test]
fn the_coordinator_gateway_ingress_restricts_9002_to_admin_clients_and_9003_to_the_broker() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let doc = policy_doc(&rendered, "coordinator-gateway-ingress");
        assert!(
            doc.contains("- Ingress") && !doc.contains("- Egress"),
            "{path}: ingress-only policy"
        );
        assert!(
            doc.contains("app: coordinator"),
            "{path}: must select the coordinator"
        );
        let r = rules(doc, "ingress");
        assert_eq!(r.len(), 3, "{path}: exactly three ingress rules, got {r:?}");
        // Rule 1: 9000/9001 only from same-namespace workload or coordinator-client pods (#100) -- never source-unrestricted.
        for p in ["port: 9000", "port: 9001"] {
            assert!(
                r[0].contains(p),
                "{path}: first rule must carry {p}: {}",
                r[0]
            );
        }
        assert!(
            r[0].contains("from:")
                && r[0].contains("kubeclaw.io/workload: \"true\"")
                && r[0].contains("kubeclaw.io/coordinator-client: \"true\"")
                && r[0].matches("podSelector").count() == 2
                && !r[0].contains("ipBlock")
                && !r[0].contains("namespaceSelector")
                && !r[0].contains("9002")
                && !r[0].contains("9003"),
            "{path}: rule 1 is 9000/9001 from exactly the two labelled peers, same namespace: {}",
            r[0]
        );
        // Rule 2: the admin port, only from pods labelled kubeclaw.io/admin-client: "true", same namespace.
        assert!(
            r[1].contains("from:")
                && r[1].contains("kubeclaw.io/admin-client: \"true\"")
                && r[1].contains("port: 9002"),
            "{path}: {}",
            r[1]
        );
        assert!(
            !r[1].contains("ipBlock")
                && !r[1].contains("namespaceSelector")
                && !r[1].contains("port: 9000")
                && !r[1].contains("port: 9001")
                && !r[1].contains("port: 9003"),
            "{path}: {}",
            r[1]
        );
        // Rule 3: the gateway port is source-restricted to the broker, nothing else.
        assert!(
            r[2].contains("from:") && r[2].contains("app: broker") && r[2].contains("port: 9003"),
            "{path}: {}",
            r[2]
        );
        assert!(
            !r[2].contains("ipBlock")
                && !r[2].contains("namespaceSelector")
                && !r[2].contains("port: 9000")
                && !r[2].contains("port: 9002"),
            "{path}: {}",
            r[2]
        );
        assert_eq!(
            doc.matches("9003").count(),
            1,
            "{path}: 9003 appears exactly once"
        );
        assert_eq!(
            doc.matches("9002").count(),
            1,
            "{path}: 9002 appears exactly once"
        );
    }
}

/// The container block of Deployment `name` (rendered), for probe assertions.
fn deployment_doc<'a>(rendered: &'a str, name: &str) -> &'a str {
    rendered
        .split("\n---")
        .find(|d| d.contains("kind: Deployment") && top_level_name(d) == name)
        .unwrap_or_else(|| panic!("Deployment {name:?} not rendered"))
}

#[test]
fn coordinator_and_broker_probes_use_the_health_endpoints_not_a_tcp_connect() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let coord = deployment_doc(&rendered, "coordinator");
        assert!(
            !coord.contains("tcpSocket"),
            "{path}: coordinator probes must not be tcpSocket"
        );
        // kustomize sorts keys, so the readiness probe's explicit failureThreshold renders ahead of httpGet.
        for (kind, lead, probe_path) in [
            (
                "readinessProbe",
                "failureThreshold: 3\n          ",
                "/readyz",
            ),
            ("livenessProbe", "", "/healthz"),
            (
                "startupProbe",
                "failureThreshold: 60\n          ",
                "/healthz",
            ),
        ] {
            assert!(
                coord.contains(&format!(
                    "{kind}:\n          {lead}httpGet:\n            path: {probe_path}\n            port: 9001\n"
                )),
                "{path}: coordinator {kind} is GET {probe_path} on 9001:\n{coord}"
            );
        }
        assert!(
            !coord.contains("grpc:"),
            "{path}: no grpc probe (k8s minimum stays 1.22)"
        );
        let broker = deployment_doc(&rendered, "broker");
        assert!(
            !broker.contains("tcpSocket"),
            "{path}: broker probes must not be tcpSocket"
        );
        for kind in ["readinessProbe", "livenessProbe"] {
            assert!(
                broker.contains(&format!(
                    "{kind}:\n          httpGet:\n            path: /healthz\n            port: 9008\n"
                )),
                "{path}: broker {kind} is GET /healthz on the health port 9008"
            );
        }
        assert!(
            broker.contains("- containerPort: 9008\n          name: broker-health\n"),
            "{path}: the broker container has the broker-health port"
        );
    }
}

#[test]
fn the_broker_may_reach_the_coordinator_gateway_port_and_no_other_coordinator_port() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let egress = rules(policy_doc(&rendered, "broker-egress"), "egress");
        let to_coord: Vec<&String> = egress
            .iter()
            .filter(|r| r.contains("app: coordinator"))
            .collect();
        assert_eq!(
            to_coord.len(),
            1,
            "{path}: exactly one broker->coordinator clause: {egress:?}"
        );
        assert!(
            to_coord[0].contains("port: 9003"),
            "{path}: {}",
            to_coord[0]
        );
        for other in ["port: 9000", "port: 9001", "port: 9002"] {
            assert!(
                !to_coord[0].contains(other),
                "{path}: broker must not reach the coordinator's {other}"
            );
        }
        // positive control: the DNS clause the base always had is still there
        assert!(
            egress.iter().any(|r| r.contains("app: broker-dns")),
            "{path}"
        );
    }
}

#[test]
fn the_kubeclaw_gateway_catalog_entry_ships_in_both_renders_and_is_a_credentialless_http_passthrough(
) {
    for (path, ns) in [
        ("deploy/overlays/production", "kubeclaw"),
        ("e2e/manifests", "kubeclaw-e2e"),
    ] {
        let json = extract_catalog_json(&kustomize(path));
        let catalog = Catalog::from_json(&json)
            .unwrap_or_else(|e| panic!("{path}: catalog must pass the real schema: {e}"));
        let e = catalog
            .entries
            .iter()
            .find(|e| e.id == "kubeclaw-gateway")
            .unwrap_or_else(|| panic!("{path}: kubeclaw-gateway entry missing"));
        match &e.destination {
            kubeclaw_broker::Destination::Host { host, port } => {
                assert_eq!(
                    host,
                    &format!("coordinator.{ns}.svc.cluster.local"),
                    "{path}"
                );
                assert_eq!(*port, 9003, "{path}");
            }
            other => panic!("{path}: must be a Host entry, got {other:?}"),
        }
        assert_eq!(e.scheme, kubeclaw_broker::UpstreamScheme::Http, "{path}");
        assert!(
            e.credential_ref.is_none() && !e.auth_required(),
            "{path}: no credential_ref -> the broker proxies without a token"
        );
        assert_eq!(
            e.base_url_envs
                .get("ANTHROPIC_BASE_URL")
                .map(String::as_str),
            Some(format!("http://broker.{ns}.svc.cluster.local:8443/kubeclaw-gateway").as_str()),
            "{path}"
        );
        // positive control: an ordinary pre-existing entry in the e2e catalog still has its credential
        if path == "e2e/manifests" {
            let anthropic = catalog
                .entries
                .iter()
                .find(|e| e.id == "anthropic")
                .unwrap();
            assert!(anthropic.auth_required());
        }
    }
}

#[test]
fn the_coordinator_declares_the_gateway_port_env_and_service_port() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let find = |kind: &str| {
            rendered
                .split("\n---")
                .find(|d| doc_kind(d) == Some(kind) && top_level_name(d) == "coordinator")
                .unwrap_or_else(|| panic!("{path}: coordinator {kind} not rendered"))
        };
        // Kustomize sorts keys: `containerPort` precedes `name`, `name` precedes `value`,
        // `name` precedes `port` precedes `targetPort`. Adjacent exact lines, so
        // `targetPort: 9003` cannot satisfy a `port: 9003` check.
        let dep = find("Deployment");
        assert!(
            dep.contains("        - containerPort: 9003\n          name: gateway\n"),
            "{path}: container port 9003 must be named gateway"
        );
        assert!(
            dep.contains("        - name: KUBECLAW_GATEWAY_BIND\n          value: 0.0.0.0:9003\n"),
            "{path}: KUBECLAW_GATEWAY_BIND must be 0.0.0.0:9003 in the coordinator Deployment"
        );
        let svc = find("Service");
        assert!(
            svc.contains("  - name: gateway\n    port: 9003\n    targetPort: 9003\n"),
            "{path}: Service gateway port: {svc}"
        );
        // positive control: the admin port entry is intact (9003 did not displace it)
        assert!(
            svc.contains("  - name: admin\n    port: 9002\n    targetPort: 9002\n"),
            "{path}: {svc}"
        );
    }
}

// ---- G6a workload identity (docs/specs/2026-10-07-v2-workload-identity.md §12, §13) ----

fn docs_of<'a>(rendered: &'a str, kind: &str) -> Vec<&'a str> {
    rendered
        .split("\n---")
        .filter(|d| d.lines().any(|l| l == format!("kind: {kind}")))
        .collect()
}

#[test]
fn the_coordinator_egress_admits_capability_pods_in_labelled_namespaces_with_one_added_peer() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let doc = policy_doc(&rendered, "coordinator-egress");
        let r = rules(doc, "egress");
        let capability_rules: Vec<&String> = r
            .iter()
            .filter(|rule| rule.contains("kubeclaw.io/role: capability"))
            .collect();
        assert_eq!(
            capability_rules.len(),
            1,
            "{path}: exactly one capability rule: {r:?}"
        );
        let rule = capability_rules[0];
        // One rule, two peers: the same-namespace pods (as before) OR labelled namespaces' pods (namespaceSelector AND
        // podSelector in ONE peer, so a label alone never opens a non-capability pod).
        assert_eq!(
            rule.matches("- podSelector:").count(),
            1,
            "{path}: the legacy same-namespace peer: {rule}"
        );
        assert_eq!(
            rule.matches("- namespaceSelector:").count(),
            1,
            "{path}: the new peer: {rule}"
        );
        assert!(
            rule.contains("kubeclaw.io/capability-namespace: \"true\""),
            "{path}: {rule}"
        );
        assert_eq!(
            rule.matches("kubeclaw.io/role: capability").count(),
            2,
            "{path}: both peers select role=capability: {rule}"
        );
        assert!(
            !rule.contains("ports:"),
            "{path}: any port, as the same-namespace peer already is: {rule}"
        );
        assert!(!rule.contains("ipBlock"), "{path}");
        assert_eq!(
            doc.matches("capability-namespace").count(),
            1,
            "{path}: no other rule mentions the label"
        );
    }
}

#[test]
fn the_coordinator_is_bound_to_system_auth_delegator_and_the_e2e_binding_is_renamed() {
    let prod = kustomize("deploy/overlays/production");
    let bindings: Vec<&str> = docs_of(&prod, "ClusterRoleBinding")
        .into_iter()
        .filter(|d| d.contains("auth-delegator"))
        .collect();
    assert_eq!(bindings.len(), 1, "{bindings:?}");
    let b = bindings[0];
    assert_eq!(top_level_name(b), "kubeclaw-coordinator-auth-delegator");
    for needle in [
        "kind: ServiceAccount",
        "name: coordinator",
        "namespace: kubeclaw",
        "kind: ClusterRole",
        "name: system:auth-delegator",
        "apiGroup: rbac.authorization.k8s.io",
    ] {
        assert!(
            b.contains(needle),
            "production binding lacks {needle:?}: {b}"
        );
    }
    assert!(
        !prod.contains("auth-delegator-e2e"),
        "the -e2e rename is an e2e-overlay setting only"
    );
    // SD14: kustomize rewrote the subject namespace; the e2e overlay renames the cluster-scoped object (collision) and
    // leaves the built-in roleRef alone.
    let e2e = kustomize("e2e/manifests");
    let b = docs_of(&e2e, "ClusterRoleBinding")
        .into_iter()
        .find(|d| d.contains("auth-delegator"))
        .expect("e2e binding");
    assert_eq!(top_level_name(b), "kubeclaw-coordinator-auth-delegator-e2e");
    assert!(
        b.contains("namespace: kubeclaw-e2e") && b.contains("name: system:auth-delegator"),
        "{b}"
    );
    assert!(!b.contains("name: system:auth-delegator-e2e"), "{b}");
}

#[test]
fn the_reference_capability_namespace_policy_is_an_unapplied_template_and_the_vehicle_is_not_in_the_overlay(
) {
    let text = std::fs::read_to_string(
        repo_root().join("deploy/reference/capability-namespace-networkpolicy.yaml"),
    )
    .expect("reference policy");
    for placeholder in ["KUBECLAW_NS", "CAPABILITY_PORT"] {
        assert!(
            text.contains(placeholder),
            "template placeholder {placeholder}"
        );
    }
    let rendered = text
        .replace("KUBECLAW_NS", "kubeclaw-e2e")
        .replace("CAPABILITY_PORT", "8080");
    for needle in [
        "name: kubeclaw-capability",
        "kubeclaw.io/role: capability",
        "policyTypes: [Ingress, Egress]",
        "app: coordinator",
        "app: broker",
        "port: 8443",
        "k8s-app: kube-dns",
        "port: 8080",
    ] {
        assert!(rendered.contains(needle), "{needle}");
    }
    assert_eq!(
        rendered
            .matches("kubernetes.io/metadata.name: kubeclaw-e2e")
            .count(),
        2,
        "coordinator ingress + broker egress"
    );
    assert!(
        !rendered.contains("ipBlock") && !rendered.contains("restricted-dns"),
        "this pod uses its namespace's normal resolver"
    );
    assert!(!rendered.contains("KUBECLAW_NS") && !rendered.contains("CAPABILITY_PORT"));
    // Not shipped by any render: a template the chart or operator applies; the e2e test applies a rendered copy.
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let r = kustomize(path);
        assert!(!r.contains("name: kubeclaw-capability"), "{path}");
        assert!(
            !r.contains("capability-external"),
            "{path}: the vehicle is applied by the test, not the overlay"
        );
    }
    let base = std::fs::read_to_string(repo_root().join("deploy/base/kustomization.yaml")).unwrap();
    assert!(
        !base.contains("reference"),
        "deploy/base must not include the reference policy"
    );
}

// ---- secret backends, Task 5: the opt-in dynamic-egress component ----------
//
// `kubectl kustomize` can render a Component directory directly, so no cluster and no wrapping overlay are needed.

#[test]
fn dynamic_egress_component_opens_only_tcp_443_and_excepts_every_private_and_reserved_range() {
    let rendered = kustomize("deploy/components/dynamic-egress");
    assert!(rendered.contains("kind: NetworkPolicy"), "{rendered}");
    assert!(
        rendered.contains("name: broker-dynamic-egress"),
        "{rendered}"
    );
    assert!(
        rendered.contains("app: broker"),
        "selects the broker only: {rendered}"
    );
    assert!(rendered.contains("cidr: 0.0.0.0/0"), "{rendered}");
    assert!(rendered.contains("port: 443"), "{rendered}");
    assert_eq!(
        rendered.matches("port:").count(),
        1,
        "exactly one port is opened: {rendered}"
    );
    assert!(rendered.contains("protocol: TCP"), "{rendered}");
    assert!(!rendered.contains("protocol: UDP"), "{rendered}");
    // Egress-only: the component must not touch the broker's ingress.
    assert!(rendered.contains("- Egress"), "{rendered}");
    assert!(!rendered.contains("- Ingress"), "{rendered}");
    // Every private/shared block of the broker's dynamic deny-list
    // (crates/broker/src/dynamic.rs PRIVATE_SHARED_SPACE) plus the E6 ranges.
    for cidr in [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "198.18.0.0/15",
        "192.0.0.0/24",
        "240.0.0.0/4",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "224.0.0.0/4",
        "0.0.0.0/8",
    ] {
        assert!(
            rendered.contains(&format!("- {cidr}")),
            "{cidr} must be in the except list: {rendered}"
        );
    }
}

#[test]
fn dynamic_egress_is_opt_in_the_production_overlay_does_not_render_it() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        !rendered.contains("broker-dynamic-egress"),
        "the base/overlay must not open broker egress to the internet by default"
    );
    assert!(
        !rendered.contains("cidr: 0.0.0.0/0"),
        "no 0.0.0.0/0 egress in the default install"
    );
}

#[test]
fn secret_backends_e2e_overlay_renders_vault_policy_and_broker_env() {
    let rendered = kustomize("e2e/manifests");
    for needle in [
        "name: vault",
        "name: kubeclaw-service-policy",
        "optional: true",
        "KUBECLAW_SERVICE_POLICY_PATH",
        "/etc/kubeclaw/service-policy",
        "KUBECLAW_VAULT_ADDR",
        "KUBECLAW_VAULT_ROLE",
        "KUBECLAW_VAULT_KV_MOUNT",
        "KUBECLAW_VAULT_PREFIX",
        "KUBECLAW_DYNAMIC_CA_BUNDLE",
        "secretName: dynamic-ca",
        "KUBECLAW_BROKER_INTERNAL_URL",
        "192.168.58.13/32",
        "acme.test",
    ] {
        assert!(
            rendered.contains(needle),
            "the e2e render lacks {needle:?}; the secret-backends fixtures are not wired"
        );
    }
}

#[test]
fn secret_backends_policy_mount_is_optional_so_an_absent_policy_disables_user_services() {
    // The policy ConfigMap volume must be `optional: true` on BOTH the broker and the coordinator and mounted as a DIRECTORY (a
    // missing optional ConfigMap + a subPath mount would create a directory where the file should be).
    let rendered = kustomize("e2e/manifests");
    for deployment in ["broker", "coordinator"] {
        let doc = rendered
            .split("\n---")
            .find(|d| {
                d.contains("kind: Deployment") && d.contains(&format!("\n  name: {deployment}\n"))
            })
            .unwrap_or_else(|| panic!("no {deployment} Deployment in the e2e render"));
        assert_eq!(
            doc.matches("name: service-policy").count(),
            2,
            "{deployment}: exactly one policy volume and one mount"
        );
        assert!(
            doc.contains("name: kubeclaw-service-policy"),
            "{deployment}: policy ConfigMap missing"
        );
        assert!(
            doc.contains("optional: true"),
            "{deployment}: the policy volume must be optional"
        );
        assert!(
            doc.contains("mountPath: /etc/kubeclaw/service-policy"),
            "{deployment}: policy mount missing"
        );
        assert!(
            !doc.contains("subPath: policy.json"),
            "{deployment}: never subPath-mount an optional ConfigMap"
        );
    }
}

#[test]
fn secret_backends_production_overlay_carries_no_secret_backend_fixture() {
    let rendered = kustomize("deploy/overlays/production");
    for needle in [
        "name: vault",
        "acme.test",
        "dynamic-ca",
        "e2e-root",
        "192.168.58.13",
    ] {
        assert!(
            !rendered.contains(needle),
            "found e2e/opt-in marker {needle:?} in the production render"
        );
    }
}

#[test]
fn secret_backends_e2e_default_backend_is_file_on_broker_and_coordinator() {
    // Every suite except secret_backends.rs runs against the default; it must stay the long-standing `file` backend on BOTH.
    let rendered = kustomize("e2e/manifests");
    for deployment in ["broker", "coordinator"] {
        let doc = rendered
            .split("\n---")
            .find(|d| {
                d.contains("kind: Deployment") && d.contains(&format!("\n  name: {deployment}\n"))
            })
            .unwrap_or_else(|| panic!("no {deployment} Deployment in the e2e render"));
        let at = doc
            .find("name: KUBECLAW_SECRET_BACKEND")
            .unwrap_or_else(|| panic!("{deployment}: no KUBECLAW_SECRET_BACKEND"));
        let value_line = doc[at..].lines().nth(1).unwrap_or_default().trim();
        assert_eq!(
            value_line, "value: file",
            "{deployment}: the e2e default backend must be file"
        );
        assert_eq!(
            doc.matches("name: KUBECLAW_SECRET_BACKEND").count(),
            1,
            "{deployment}: duplicate backend env"
        );
    }
}

#[test]
fn secret_backends_kube_api_egress_is_port_restricted() {
    // The kube-apiserver entity alone is the whole node address (it exposed the kubelet); the rule must carry toPorts.
    let rendered = kustomize("e2e/manifests");
    let doc = rendered
        .split("\n---")
        .find(|d| d.contains("name: broker-egress-apiserver\n"))
        .expect("broker-egress-apiserver CiliumNetworkPolicy");
    assert!(
        doc.contains("toPorts"),
        "broker-egress-apiserver must restrict ports"
    );
    assert!(
        doc.contains("\"8443\"") && doc.contains("\"443\""),
        "the apiserver ports must be allowed"
    );
}

fn read_doc(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

fn assert_mentions(doc_name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(
        missing.is_empty(),
        "{doc_name} does not mention: {missing:?}"
    );
}

#[test]
fn docs_install_covers_backends_policy_dynamic_egress_and_upgrade() {
    let doc = read_doc("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "## Operating secret backends and dynamic services",
            // the plain statements (spec U10 d)
            "zero-dependency",
            "recommended for production",
            "compromised broker exposes every secret",
            "etcd encryption at rest",
            // every env name
            "KUBECLAW_SECRET_BACKEND",
            "KUBECLAW_SECRET_CACHE_SECONDS",
            "KUBECLAW_VAULT_ADDR",
            "KUBECLAW_VAULT_ROLE",
            "KUBECLAW_VAULT_KV_MOUNT",
            "KUBECLAW_VAULT_PREFIX",
            "KUBECLAW_VAULT_CA_BUNDLE",
            "KUBECLAW_VAULT_TOKEN_FILE",
            "KUBECLAW_SERVICE_POLICY_PATH",
            "KUBECLAW_DYNAMIC_CA_BUNDLE",
            "KUBECLAW_BROKER_INTERNAL_URL",
            "KUBECLAW_INTERNAL_LISTEN",
            "KUBECLAW_INTERNAL_RANGES",
            // backends
            "kubeclaw-secrets-external",
            "k8s:<name>#<key>",
            "vault:<mount>/<path>#<field>",
            "backend_read_only",
            "secret_store_unavailable",
            "RoutedSecretStore",
            // policy, modes, grants
            "host_patterns",
            "allow_private_cidrs",
            "max_services_per_user",
            "services:propose",
            "services:create_own",
            "admin:secrets",
            "admin:services",
            "deploy/components/service-policy",
            "deploy/components/secret-backend-kubernetes",
            "deploy/components/metrics",
            "deploy/secret-namespaces",
            // dynamic egress
            "deploy/components/dynamic-egress",
            "toFQDNs",
            "destination_denied",
            // internal port, replicas, upgrade
            "8444",
            "single broker replica",
            "0034_secret_backends",
            "0037_service_notice",
        ],
    );
}

#[test]
fn docs_tool_guide_covers_user_services() {
    let doc = read_doc("docs/tool-author-guide.md");
    assert_mentions(
        "docs/tool-author-guide.md",
        &doc,
        &[
            "user_services",
            "KUBECLAW_SERVICE_URL",
            "KUBECLAW_SERVICE_<NAME>_URL",
            "reference/tool-http-request",
            "/secret",
            "needs a direct conversation",
            "secret_missing",
            "binding_mismatch",
            "upstream returned",
        ],
    );
}

#[test]
fn docs_channel_guide_covers_redaction_and_secret_interception() {
    let doc = read_doc("docs/channel-adapter-guide.md");
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &doc,
        &[
            "redaction",
            "native_message_id",
            "Redact",
            "/secret",
            "conversation_kind",
            "DIRECT",
            "reference/channel-matrix",
            "secret_refused",
        ],
    );
}

#[test]
fn docs_project_state_records_the_milestone_and_accepted_risks_247_to_263() {
    let doc = read_doc("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "docs/specs/2026-10-10-v2-secret-backends.md",
            "feat/secret-backends",
        ],
    );
    for n in 247..=263 {
        assert!(
            doc.lines().any(|l| l.starts_with(&format!("{n}. **"))),
            "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}"
        );
    }
    // Spec section 8 lists ten, section 10 A1 an eleventh (257); 258-262 are the residuals found during implementation and 263 came
    // from the final review (hostile upstream can trigger the `/secret` hint). 264 onward belong to the next milestone's test.
}

#[test]
fn docs_project_state_records_conversation_deletion_and_accepted_risks_264_to_271() {
    let doc = read_doc("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "docs/specs/2026-10-14-v2-conversation-deletion.md",
            "feat/conversation-deletion",
        ],
    );
    for n in 264..=271 {
        assert!(
            doc.lines().any(|l| l.starts_with(&format!("{n}. **"))),
            "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}"
        );
    }
    assert!(
        !doc.lines().any(|l| l.starts_with("638. **")),
        "unexpected risk 638: update this test when a risk is added deliberately (272-280 are pinned in docs_issues_51_90.rs, 281-287 in docs_deferred_adapter_issues.rs, 288-290 in crates/coordinator/tests/docs_device_identity.rs, 291-337 in docs_subagents.rs, 338-343 in docs_parked_approval_notices.rs, 344-351 in docs_exec_templates.rs, 352-361 in docs_sandbox_exec.rs, 362-368 in docs_warm_sandboxes.rs, 369-374 in docs_managed_volumes.rs, 375-380 in docs_channel_output.rs, 381-385 in docs_thinking.rs, 386-389 in docs_subagent_thinking.rs, 390-394 in docs_activity.rs, 395-397 in docs_activity_roster.rs, 398-404 in docs_tool_output_rules.rs, 405-410 in docs_usage_budgets.rs, 411-420 in docs_turn_resume.rs, 421-428 in docs_data_governance.rs, 429-433 in docs_ecosystem.rs, 434-440 in docs_agent_run_api.rs, 441-444 in docs_runtime_safety.rs, 445-448 in docs_governance.rs, 449 in docs_governance.rs, 450, 451-452 in docs_ecosystem.rs, 453-461 in docs_multi_llm.rs, 462-468 in docs_multi_install.rs, 469-475 in docs_voice.rs, 476-480 in docs_scenario_review.rs, 481-549 in docs_governance.rs, 550-562 in docs_task_target_scope.rs, 563-569 in docs_security_fixes.rs, 570-575 in docs_token_binding.rs, 576-581 in docs_task_budgets.rs, 582-586 in docs_guard_coverage.rs, 587-591 in docs_task_state_visibility.rs, 592 in docs_secret_channel_gate.rs, 593 in docs_speaker_labels_summaries.rs, 594-597 in docs_broker_resilience.rs, 598 in docs_guard_rewrite_rejudge.rs, 599 in docs_scoped_egress_bound.rs, 600-602 in docs_schedule_controls.rs, 603-604 in docs_task_listing.rs, 605-608 in docs_capability_notices.rs, 609-610 in docs_self_cancel.rs, 611-612 in docs_cancel_events.rs, 613 in docs_nested_result_guards.rs, 614 in docs_hook_scope_own_runs.rs, 615-616 in docs_tool_result_ids_round_trip.rs, 617 in docs_tool_result_filtered_flag.rs, 618-628 in docs_run_file_export.rs, 629-631 in docs_egress_profiles.rs, 632 in docs_governance.rs, 633-637 in docs_task_bound_tool_calls.rs)"
    );
}

#[test]
fn docs_install_states_the_key_security_warnings_and_rollback() {
    let doc = read_doc("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "`\"*\"` alone means any public host",
            "open HTTPS egress",
            "`KUBECLAW_VAULT_CA_BUNDLE` pins trust",
            "compromised broker exposes every secret",
            "orphans managed values",
            "### Switching backends: order, smoke test and rollback",
            "**Rollback to `file`.**",
            "**Disabling user services.**",
            "Not stored. This deployment cannot store keys.",
        ],
    );
}

// ---- deploy hardening (#100 #101 #103 #104) ----

#[test]
fn positive_control_the_rules_helper_sees_an_unrestricted_rule() {
    // The #100 assertion above relies on `from:` being visible in a rendered rule; prove the helper can see its absence too.
    let synthetic = "spec:\n  ingress:\n  - ports:\n    - port: 9000\n  - from:\n    - podSelector: {}\n    ports:\n    - port: 9002\n  podSelector: {}\n";
    let r = rules(synthetic, "ingress");
    assert_eq!(r.len(), 2);
    assert!(!r[0].contains("from:") && r[1].contains("from:"));
}

const POSTGRES_DIGEST: &str =
    "postgres:16-alpine@sha256:721873c34ceb9f8d8fc265984940dc982404c105f19ad51be9fdc5970a6080ea";

#[test]
fn postgres_is_pinned_by_digest_and_only_the_coordinator_and_postgres_clients_may_ingress_on_5432()
{
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let pg = deployment_doc(&rendered, "postgres");
        assert!(
            pg.contains(&format!("image: {POSTGRES_DIGEST}")),
            "{path}: postgres image must be digest-pinned:\n{pg}"
        );
        let doc = policy_doc(&rendered, "postgres-ingress");
        assert!(
            doc.contains("- Ingress") && !doc.contains("- Egress") && doc.contains("app: postgres"),
            "{path}: ingress-only policy selecting postgres: {doc}"
        );
        let r = rules(doc, "ingress");
        assert_eq!(r.len(), 1, "{path}: exactly one ingress rule: {r:?}");
        assert!(
            r[0].contains("from:")
                && r[0].contains("app: coordinator")
                && r[0].contains("kubeclaw.io/postgres-client: \"true\"")
                && r[0].matches("- podSelector:").count() == 2
                && r[0].matches("port: ").count() == 1
                && r[0].contains("port: 5432")
                && !r[0].contains("ipBlock")
                && !r[0].contains("namespaceSelector"),
            "{path}: {}",
            r[0]
        );
        // postgres-egress stays Egress-only (deny-all): the ingress policy is a separate object.
        assert!(!policy_doc(&rendered, "postgres-egress").contains("- Ingress"));
    }
}

/// The text of the first `securityContext:` block at `indent` spaces inside `doc` (up to the next line at or below that indent).
fn security_context_at<'a>(doc: &'a str, indent: usize) -> &'a str {
    let marker = format!("\n{}securityContext:\n", " ".repeat(indent));
    let start = doc
        .find(&marker)
        .unwrap_or_else(|| panic!("no securityContext at indent {indent}:\n{doc}"))
        + 1;
    let rest = &doc[start..];
    let body_start = rest.find('\n').unwrap() + 1;
    let end = rest[body_start..]
        .lines()
        .scan(body_start, |pos, l| {
            let at = *pos;
            *pos += l.len() + 1;
            Some((at, l))
        })
        .find(|(_, l)| !l.is_empty() && l.len() - l.trim_start().len() <= indent)
        .map(|(at, _)| at)
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The pod-level and container-level hardening the three platform pods must carry (#103), each in its own block.
fn assert_hardened(path: &str, name: &str, doc: &str, run_as: &str) {
    // kustomize renders the pod securityContext at 6 spaces and the container's at 8.
    let pod = security_context_at(doc, 6);
    for needle in [
        "runAsNonRoot: true".to_string(),
        format!("runAsUser: {run_as}"),
        format!("runAsGroup: {run_as}"),
        "type: RuntimeDefault".to_string(),
    ] {
        assert!(
            pod.contains(&needle),
            "{path}: {name} pod securityContext lacks `{needle}`:\n{pod}"
        );
    }
    let ctr = security_context_at(doc, 8);
    for needle in [
        "allowPrivilegeEscalation: false",
        "readOnlyRootFilesystem: true",
        "drop:\n",
        "- ALL",
    ] {
        assert!(
            ctr.contains(needle),
            "{path}: {name} container securityContext lacks `{needle}`:\n{ctr}"
        );
    }
    assert!(
        !ctr.contains("readOnlyRootFilesystem: false"),
        "{path}: {name}"
    );
}

#[test]
fn coordinator_broker_and_postgres_carry_a_container_security_context() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let coord = deployment_doc(&rendered, "coordinator");
        let broker = deployment_doc(&rendered, "broker");
        let pg = deployment_doc(&rendered, "postgres");
        assert_hardened(path, "coordinator", coord, "65532");
        assert_hardened(path, "broker", broker, "65532");
        assert_hardened(path, "postgres", pg, "70");
        // read-only root needs the writable scratch the processes use.
        for (n, d) in [("coordinator", coord), ("broker", broker), ("postgres", pg)] {
            assert!(
                d.contains("mountPath: /tmp"),
                "{path}: {n} needs a /tmp emptyDir"
            );
        }
        assert!(pg.contains("mountPath: /var/run/postgresql"), "{path}");
        assert!(
            pg.contains("fsGroup: 70"),
            "{path}: postgres PVC must be group-writable"
        );
        assert!(coord.contains("fsGroup: 65532") && broker.contains("fsGroup: 65532"));
    }
}

#[test]
fn the_broker_port_is_named_http_because_the_listener_is_plain_http() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let broker = deployment_doc(&rendered, "broker");
        assert!(
            broker.contains("- containerPort: 8443\n          name: http\n"),
            "{path}: broker container port 8443 is named http:\n{broker}"
        );
        let svc = rendered
            .split("\n---")
            .find(|d| d.contains("\nkind: Service\n") && top_level_name(d) == "broker")
            .expect("broker Service");
        assert!(svc.contains("name: http\n    port: 8443"), "{path}: {svc}");
        assert!(
            !rendered.contains("name: https"),
            "{path}: no port may still be named https"
        );
    }
}

/// The shell function `name() { ... }` body in the probe manifest (NOT the header comments, which mention the same words).
fn shell_fn<'a>(script: &'a str, name: &str) -> &'a str {
    let start = script
        .find(&format!("\n          {name}() {{"))
        .unwrap_or_else(|| panic!("no shell function {name} in the probe"));
    let rest = &script[start + 1..];
    let end = rest.find("\n          }\n").expect("function end") + 1;
    &rest[..end]
}

/// Every non-comment line that invokes the denial helper, i.e. the actual command lines.
fn command_lines<'a>(script: &'a str, prefix: &str) -> Vec<&'a str> {
    script
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with(prefix))
        .collect()
}

fn assert_probe_denials_are_gated(probe: &str) -> Result<(), String> {
    let f = shell_fn(probe, "denied_unlabelled");
    if !f.contains("if reach \"coordinator.$NS.svc.cluster.local\" 9002; then") {
        return Err(format!(
            "denied_unlabelled is not gated on reaching 9002:\n{f}"
        ));
    }
    let calls = command_lines(probe, "denied_unlabelled denied-unlabelled-");
    for n in ["coordinator-9000", "coordinator-9001", "postgres-5432"] {
        if !calls
            .iter()
            .any(|l| l.starts_with(&format!("denied_unlabelled denied-unlabelled-{n} ")))
        {
            return Err(format!("no denied_unlabelled call for {n}: {calls:?}"));
        }
    }
    // The T1 Job's postgres denial is gated on the 9002 control (there is no control-postgres-5432 since #104).
    let job_line = command_lines(probe, "denied  postgres-5432");
    if job_line.len() != 1 || !job_line[0].contains("control-coordinator-9002") {
        return Err(format!(
            "T1 postgres denial is not gated on control-coordinator-9002: {job_line:?}"
        ));
    }
    if probe
        .lines()
        .any(|l| l.trim_start().starts_with("allowed control-postgres-5432"))
    {
        return Err("control-postgres-5432 must not exist: postgres-ingress admits only the coordinator and postgres-client pods".into());
    }
    Ok(())
}

#[test]
fn the_netpol_probe_proves_labelled_allowed_and_unlabelled_denied_on_9000_9001_and_5432() {
    let probe = read_doc("deploy/reference/netpol-probe.yaml");
    assert_mentions(
        "deploy/reference/netpol-probe.yaml",
        &probe,
        &[
            "allowed coordinator-9000 reach",
            "allowed coordinator-9001 reach",
        ],
    );
    assert_probe_denials_are_gated(&probe).unwrap();
    // Positive control for the checker itself: removing the gate (the 9002 reach) must be detected.
    let ungated = probe.replacen(
        "if reach \"coordinator.$NS.svc.cluster.local\" 9002; then",
        "if true; then",
        1,
    );
    assert!(
        assert_probe_denials_are_gated(&ungated).is_err(),
        "checker accepted a probe with the gate removed"
    );
    // ... and so must gating the T1 postgres denial on a nonexistent postgres control.
    let wrong = probe.replace(
        "denied  postgres-5432    control-coordinator-9002",
        "denied  postgres-5432    control-postgres-5432   ",
    );
    assert!(assert_probe_denials_are_gated(&wrong).is_err());
}

#[test]
fn docs_install_documents_the_9000_9001_label_rule_and_the_changelog_records_it() {
    let doc = read_doc("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            "kubeclaw.io/coordinator-client",
            "postgres-ingress",
            "namespaceSelector",
        ],
    );
    let log = read_doc("CHANGELOG.md");
    let v010 = log.find("## [0.1.0]").expect("0.1.0 section");
    assert!(
        log[v010..].contains("kubeclaw.io/coordinator-client"),
        "CHANGELOG [0.1.0] must record the 9000/9001 label requirement"
    );
}

// ---- v2 metrics endpoint, Task 2: the opt-in metrics component (deploy/components/metrics) ----
//
// The component patches the coordinator Deployment, so it cannot render alone. Each test writes a throwaway overlay
// under e2e/target (git-ignored) that composes it over the production overlay, with relative paths as kustomize requires.

fn render_metrics_overlay(name: &str, components: &[&str]) -> String {
    let id = unique_render_id(name);
    let dir = repo_root().join("e2e/target").join(&id);
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let mut k = String::from("resources:\n  - ../../../deploy/overlays/production\ncomponents:\n");
    for c in components {
        k.push_str(&format!("  - ../../../deploy/components/{c}\n"));
    }
    std::fs::write(dir.join("kustomization.yaml"), k).expect("write fixture");
    kustomize(&format!("e2e/target/{id}"))
}

/// Removes the throwaway render dir on drop, including when kustomize or an assertion panics.
struct RemoveDir(std::path::PathBuf);
impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn render_docs(rendered: &str) -> Vec<&str> {
    rendered.split("\n---\n").collect()
}

fn doc_of<'a>(docs: &[&'a str], kind: &str, name: &str) -> Option<&'a str> {
    docs.iter().copied().find(|d| {
        d.contains(&format!("\nkind: {kind}\n")) && d.contains(&format!("\n  name: {name}\n"))
    })
}

fn assert_metrics_policy_single_peer(rendered: &str) {
    assert_metrics_policy_for(rendered, "coordinator-metrics-ingress", "coordinator", 9004);
}

fn assert_metrics_policy_for(rendered: &str, policy: &str, app: &str, port: u16) {
    let docs = render_docs(rendered);
    let np = doc_of(&docs, "NetworkPolicy", policy)
        .unwrap_or_else(|| panic!("{policy} missing: {rendered}"));
    let v: policy_lines::Policy = policy_lines::parse(np);
    assert_eq!(
        np.matches("- from:").count(),
        1,
        "exactly one `- from:` in the policy: {np}"
    );
    assert_eq!(v.from_peers, 1, "exactly one from peer: {np}");
    assert!(v.peer_has_both, "the one peer carries both selectors: {np}");
    assert!(np.contains(&format!("app: {app}\n")), "{np}");
    assert!(np.contains("- Ingress") && !np.contains("- Egress"), "{np}");
    assert_eq!(np.matches("port: ").count(), 1, "exactly one port: {np}");
    assert_eq!(np.matches(&format!("port: {port}\n")).count(), 1, "{np}");
    assert!(np.contains("protocol: TCP"), "{np}");
    assert_eq!(
        np.matches("kubeclaw.io/metrics-scraper: \"true\"").count(),
        2,
        "namespace and pod selector labels: {np}"
    );
}

/// Minimal line-based inspection of the rendered policy (kustomize emits 2-space, alphabetised YAML).
mod policy_lines {
    pub struct Policy {
        pub from_peers: usize,
        pub peer_has_both: bool,
    }

    pub fn parse(doc: &str) -> Policy {
        let lines: Vec<&str> = doc.lines().collect();
        let from_at = lines
            .iter()
            .position(|l| l.trim_end() == "  - from:")
            .expect("ingress rule with `from`");
        // Peers are the `    - ` items under `from`, until the rule's `    ports:` key.
        let mut peers: Vec<Vec<&str>> = Vec::new();
        for l in &lines[from_at + 1..] {
            if l.starts_with("    ports:") || !l.starts_with("    ") {
                break;
            }
            if l.starts_with("    - ") {
                peers.push(vec![l]);
            } else if let Some(p) = peers.last_mut() {
                p.push(l);
            }
        }
        let has = |p: &Vec<&str>, key: &str| {
            let i = p
                .iter()
                .position(|l| l.trim_start_matches(['-', ' ']) == key);
            i.map(|i| {
                p[i + 1..]
                    .iter()
                    .take(3)
                    .any(|l| l.contains("kubeclaw.io/metrics-scraper: \"true\""))
            })
            .unwrap_or(false)
        };
        Policy {
            from_peers: peers.len(),
            peer_has_both: peers.len() == 1
                && has(&peers[0], "namespaceSelector:")
                && has(&peers[0], "podSelector:"),
        }
    }
}

#[test]
fn base_alone_exposes_no_metrics_port() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(!rendered.contains("9004"), "base must not mention 9004");
    assert!(!rendered.contains("9005"), "base must not mention 9005");
    assert!(
        !rendered.contains("KUBECLAW_BROKER_METRICS_BIND"),
        "{rendered}"
    );
    assert!(!rendered.contains("KUBECLAW_METRICS_BIND"), "{rendered}");
    let docs = render_docs(&rendered);
    assert!(doc_of(&docs, "NetworkPolicy", "coordinator-metrics-ingress").is_none());
    assert!(doc_of(&docs, "NetworkPolicy", "broker-metrics-ingress").is_none());
}

#[test]
fn metrics_component_adds_env_port_and_single_peer_policy() {
    let rendered = render_metrics_overlay("metrics", &["metrics"]);
    assert_metrics_policy_single_peer(&rendered);
    let docs = render_docs(&rendered);
    let dep = doc_of(&docs, "Deployment", "coordinator").expect("coordinator");
    assert!(
        dep.contains("- name: KUBECLAW_METRICS_BIND\n          value: 0.0.0.0:9004"),
        "{dep}"
    );
    assert!(
        dep.contains("- containerPort: 9004\n          name: metrics\n          protocol: TCP"),
        "{dep}"
    );
    // The gateway policy is untouched and the existing ports remain.
    let gw = doc_of(&docs, "NetworkPolicy", "coordinator-gateway-ingress").expect("gateway policy");
    assert!(!gw.contains("9004"), "{gw}");
    for p in ["9000", "9001", "9002", "9003"] {
        assert!(dep.contains(&format!("containerPort: {p}")), "{p}: {dep}");
    }
    // Only the policy above and the coordinator mention 9004.
    for d in docs.iter().filter(|d| d.contains("9004")) {
        assert!(
            d.contains("name: coordinator-metrics-ingress\n") || d.contains("name: coordinator\n"),
            "unexpected 9004 mention: {d}"
        );
    }
    assert_broker_metrics(&rendered);
}

/// The broker half of the component: env and `metrics` port on the broker Deployment, one additive single-peer policy on
/// 9005 only, and nothing else (broker-ingress included) naming 9005.
fn assert_broker_metrics(rendered: &str) {
    assert_metrics_policy_for(rendered, "broker-metrics-ingress", "broker", 9005);
    let docs = render_docs(rendered);
    let dep = doc_of(&docs, "Deployment", "broker").expect("broker");
    assert!(
        dep.contains("- name: KUBECLAW_BROKER_METRICS_BIND\n          value: 0.0.0.0:9005"),
        "{dep}"
    );
    assert!(
        dep.contains("- containerPort: 9005\n          name: metrics\n        ")
            && !dep.contains("- containerPort: 9005\n          name: metrics\n          protocol"),
        "{dep}"
    );
    for p in ["8443", "8444"] {
        assert!(dep.contains(&format!("containerPort: {p}")), "{p}: {dep}");
    }
    assert!(
        !dep.contains("9004"),
        "the broker does not get the coordinator's port: {dep}"
    );
    let ingress = doc_of(&docs, "NetworkPolicy", "broker-ingress").expect("broker-ingress");
    assert!(
        !ingress.contains("9005"),
        "broker-ingress is not patched: {ingress}"
    );
    for d in docs.iter().filter(|d| d.contains("9005")) {
        assert!(
            d.contains("name: broker-metrics-ingress\n") || d.contains("name: broker\n"),
            "unexpected 9005 mention: {d}"
        );
    }
}

#[test]
fn metrics_component_composes_with_single_namespace_without_touching_its_policy() {
    let rendered = render_metrics_overlay("metrics-single-ns", &["metrics", "single-namespace"]);
    assert_metrics_policy_single_peer(&rendered);
    let docs = render_docs(&rendered);
    assert!(
        !rendered.contains("\nkind: ClusterRole\n"),
        "single-namespace still applies"
    );
    let coord = doc_of(&docs, "NetworkPolicy", "coordinator-egress").expect("coordinator-egress");
    assert!(
        !coord.contains("kubeclaw.io/capability-namespace"),
        "{coord}"
    );
    assert_broker_metrics(&rendered);
}

// ---- v2 warm sandboxes: the opt-in RBAC component (deploy/components/warm-sandboxes) ----

/// Like `render_metrics_overlay`, plus a `namespace:` so the Role and binding are namespaced as they are when an overlay includes the component.
fn render_warm_overlay(name: &str, components: &[&str]) -> String {
    let id = unique_render_id(name);
    let dir = repo_root().join("e2e/target").join(&id);
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let mut k = String::from(
        "namespace: warm-ns\nresources:\n  - ../../../deploy/overlays/production\ncomponents:\n",
    );
    for c in components {
        k.push_str(&format!("  - ../../../deploy/components/{c}\n"));
    }
    std::fs::write(dir.join("kustomization.yaml"), k).expect("write fixture");
    kustomize(&format!("e2e/target/{id}"))
}

#[test]
fn warm_sandboxes_component_adds_exactly_one_namespaced_role_and_binding_with_and_without_single_namespace(
) {
    for (name, components) in [
        ("warm", vec!["warm-sandboxes"]),
        ("warm-single-ns", vec!["warm-sandboxes", "single-namespace"]),
    ] {
        let base = render_warm_overlay(&format!("{name}-base"), &components[1..]);
        let rendered = render_warm_overlay(name, &components);
        let docs = render_docs(&rendered);
        let role =
            doc_of(&docs, "Role", "kubeclaw-coordinator-warm-sandboxes").expect("the warm Role");
        assert!(role.contains("namespace: warm-ns"), "{role}");
        for needle in [
            "- pods\n",
            "- pods/exec\n",
            "- create\n",
            "- delete\n",
            "- get",
        ] {
            assert!(role.contains(needle), "role lacks {needle:?}: {role}");
        }
        assert!(
            !role.contains("secrets") && !role.contains("'*'") && !role.contains("- '*'"),
            "{role}"
        );
        let binding = doc_of(&docs, "RoleBinding", "kubeclaw-coordinator-warm-sandboxes")
            .expect("the warm RoleBinding");
        assert!(
            binding.contains("name: coordinator\n") && binding.contains("namespace: warm-ns"),
            "{binding}"
        );
        // The component adds the Role and the binding and nothing else, and the default render has neither.
        assert_eq!(
            rendered
                .matches("kubeclaw-coordinator-warm-sandboxes")
                .count(),
            3,
            "Role + RoleBinding names and roleRef"
        );
        assert!(
            !base.contains("warm-sandboxes"),
            "a render without the component carries no warm RBAC"
        );
        assert_eq!(render_docs(&rendered).len(), render_docs(&base).len() + 2);
        if components.contains(&"single-namespace") {
            assert!(
                !rendered.contains("\nkind: ClusterRole\n"),
                "the component must not bring cluster-scoped RBAC"
            );
        }
    }
}

// ---- run file export: the opt-in component (deploy/components/exports) ----

#[test]
fn exports_component_adds_env_secret_refs_and_one_narrow_egress_policy() {
    for (name, components) in [
        ("exports", vec!["exports"]),
        ("exports-single-ns", vec!["exports", "single-namespace"]),
    ] {
        let base = render_metrics_overlay(&format!("{name}-base"), &components[1..]);
        let rendered = render_metrics_overlay(name, &components);
        let docs = render_docs(&rendered);
        let dep = doc_of(&docs, "Deployment", "coordinator").expect("coordinator");
        for needle in [
            "- name: KUBECLAW_EXPORTS\n          value: \"true\"",
            "- name: KUBECLAW_EXPORT_S3_ENDPOINT\n",
            "- name: KUBECLAW_EXPORT_S3_REGION\n",
            "- name: KUBECLAW_EXPORT_S3_BUCKET\n",
            "- name: KUBECLAW_EXPORT_S3_ACCESS_KEY_ID\n          valueFrom:\n            secretKeyRef:\n              key: access-key-id\n              name: export-bucket-credentials",
            "- name: KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY\n          valueFrom:\n            secretKeyRef:\n              key: secret-access-key\n              name: export-bucket-credentials",
        ] {
            assert!(dep.contains(needle), "coordinator lacks {needle:?}: {dep}");
        }
        assert!(
            !render_docs(&base)
                .iter()
                .any(|d| d.contains("KUBECLAW_EXPORT")),
            "a render without the component carries no export setting"
        );
        let np = doc_of(&docs, "NetworkPolicy", "coordinator-export-egress")
            .expect("the export egress policy");
        assert!(
            np.contains("policyTypes:\n  - Egress") && !np.contains("Ingress"),
            "{np}"
        );
        // One rule, one address block, one TCP port.
        assert_eq!(np.matches("ipBlock:").count(), 1, "{np}");
        assert_eq!(np.matches("port: ").count(), 1, "{np}");
        assert!(
            np.contains("protocol: TCP") && np.contains("port: 3900"),
            "{np}"
        );
        assert!(
            np.contains("app: coordinator") && !np.contains("0.0.0.0/0"),
            "{np}"
        );
        // The base egress policy is untouched.
        let (a, b) = (
            doc_of(&docs, "NetworkPolicy", "coordinator-egress").expect("egress"),
            doc_of(&render_docs(&base), "NetworkPolicy", "coordinator-egress").expect("egress"),
        );
        assert_eq!(a, b);
        assert_eq!(render_docs(&rendered).len(), render_docs(&base).len() + 1);
    }
}

// ---- per-task network policies: the opt-in RBAC component (deploy/components/task-network-policies) ----

#[test]
fn task_network_policies_component_adds_exactly_one_namespaced_role_and_binding_with_and_without_single_namespace(
) {
    for (name, components) in [
        ("tnp", vec!["task-network-policies"]),
        (
            "tnp-single-ns",
            vec!["task-network-policies", "single-namespace"],
        ),
    ] {
        let base = render_warm_overlay(&format!("{name}-base"), &components[1..]);
        let rendered = render_warm_overlay(name, &components);
        let docs = render_docs(&rendered);
        let role = doc_of(&docs, "Role", "kubeclaw-coordinator-task-network-policies")
            .expect("the task-network-policies Role");
        assert!(role.contains("namespace: warm-ns"), "{role}");
        for needle in [
            "- networkpolicies\n",
            "- networking.k8s.io\n",
            "- get\n",
            "- list\n",
            "- create\n",
            "- delete",
        ] {
            assert!(role.contains(needle), "role lacks {needle:?}: {role}");
        }
        for forbidden in [
            "secrets",
            "pods",
            "- '*'",
            "- patch",
            "- update",
            "- watch",
            "- deletecollection",
        ] {
            assert!(
                !role.contains(forbidden),
                "role must not carry {forbidden:?}: {role}"
            );
        }
        // Exactly one rule, exactly the four verbs.
        let value: Value = serde_yaml::from_str(role).expect("role yaml");
        let rules = value["rules"].as_sequence().expect("rules");
        assert_eq!(rules.len(), 1, "{role}");
        assert_eq!(
            rules[0]["resources"],
            serde_yaml::from_str::<Value>("[networkpolicies]").unwrap(),
            "{role}"
        );
        assert_eq!(
            rules[0]["apiGroups"],
            serde_yaml::from_str::<Value>("[networking.k8s.io]").unwrap(),
            "{role}"
        );
        let verbs: Vec<&str> = rules[0]["verbs"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(verbs, ["get", "list", "create", "delete"], "{role}");
        let binding = doc_of(
            &docs,
            "RoleBinding",
            "kubeclaw-coordinator-task-network-policies",
        )
        .expect("the task-network-policies RoleBinding");
        assert!(
            binding.contains("name: coordinator\n") && binding.contains("namespace: warm-ns"),
            "{binding}"
        );
        assert_eq!(
            rendered
                .matches("kubeclaw-coordinator-task-network-policies")
                .count(),
            3,
            "Role + RoleBinding names and roleRef"
        );
        assert!(
            !base.contains("task-network-policies"),
            "a render without the component carries no task policy RBAC"
        );
        assert_eq!(render_docs(&rendered).len(), render_docs(&base).len() + 2);
        if components.contains(&"single-namespace") {
            assert!(
                !rendered.contains("\nkind: ClusterRole\n"),
                "the component must not bring cluster-scoped RBAC"
            );
        }
    }
}

#[test]
fn deployer_role_may_read_the_task_policy_role_by_name() {
    let docs = yaml_docs(&kustomize("deploy/reference/deployer"));
    let role = find(&docs, "Role", "kubeclaw-deployer");
    let rules = role["rules"].as_sequence().unwrap();
    let read = rules
        .iter()
        .find(|r| r["resources"][0] == "roles")
        .expect("the roles/rolebindings read rule");
    let names: Vec<&str> = read["resourceNames"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"kubeclaw-coordinator-task-network-policies"),
        "{names:?}"
    );
    let verbs: Vec<&str> = read["verbs"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(verbs, ["get"]);
    // The deployer only ever reads the Role: its networkpolicies rule is the one the overlay itself needs
    // (no delete) and no rule names the task policy objects.
    for rule in rules
        .iter()
        .filter(|r| r["resources"][0] == "networkpolicies")
    {
        let verbs: Vec<&str> = rule["verbs"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(verbs, ["get", "list", "create", "patch"]);
        assert!(rule.get("resourceNames").is_none());
    }
}

#[test]
fn the_task_policy_admission_reference_is_audit_by_default_and_in_no_kustomization() {
    let text = std::fs::read_to_string(
        repo_root().join("deploy/reference/task-network-policy-admission.yaml"),
    )
    .expect("read the reference");
    let docs = yaml_docs(&text);
    let kinds: Vec<&str> = docs.iter().map(|d| d["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "ValidatingAdmissionPolicy",
            "ValidatingAdmissionPolicyBinding"
        ]
    );
    assert_eq!(
        docs[1]["spec"]["validationActions"],
        serde_yaml::from_str::<Value>("[Audit]").unwrap(),
        "the shipped reference starts in Audit"
    );
    // It is a template: no kustomization under deploy/ or e2e/ may list it.
    fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "target") {
                    continue;
                }
                walk(&path, hits);
            } else if path.file_name().is_some_and(|n| n == "kustomization.yaml")
                && std::fs::read_to_string(&path)
                    .unwrap_or_default()
                    .lines()
                    .any(|l| {
                        !l.trim_start().starts_with('#')
                            && l.contains("task-network-policy-admission")
                    })
            {
                hits.push(path.display().to_string());
            }
        }
    }
    let mut hits = Vec::new();
    for root in ["deploy", "e2e"] {
        walk(&repo_root().join(root), &mut hits);
    }
    assert!(hits.is_empty(), "referenced by a kustomization: {hits:?}");
}

// ---- v2 managed volumes: the opt-in RBAC component (deploy/components/managed-volumes) ----

#[test]
fn managed_volumes_component_adds_exactly_one_namespaced_role_and_binding_with_and_without_single_namespace(
) {
    for (name, components) in [
        ("vol", vec!["managed-volumes"]),
        ("vol-single-ns", vec!["managed-volumes", "single-namespace"]),
    ] {
        let base = render_warm_overlay(&format!("{name}-base"), &components[1..]);
        let rendered = render_warm_overlay(name, &components);
        let docs = render_docs(&rendered);
        let role = doc_of(&docs, "Role", "kubeclaw-coordinator-managed-volumes")
            .expect("the managed-volumes Role");
        assert!(role.contains("namespace: warm-ns"), "{role}");
        for needle in [
            "- persistentvolumeclaims\n",
            "- create\n",
            "- delete",
            "- get\n",
            "- list\n",
        ] {
            assert!(role.contains(needle), "role lacks {needle:?}: {role}");
        }
        for forbidden in [
            "secrets",
            "pods",
            "- '*'",
            "- patch",
            "- update",
            "- watch",
            "persistentvolumes\n",
        ] {
            assert!(
                !role.contains(forbidden),
                "role must not carry {forbidden:?}: {role}"
            );
        }
        let binding = doc_of(&docs, "RoleBinding", "kubeclaw-coordinator-managed-volumes")
            .expect("the managed-volumes RoleBinding");
        assert!(
            binding.contains("name: coordinator\n") && binding.contains("namespace: warm-ns"),
            "{binding}"
        );
        assert_eq!(
            rendered
                .matches("kubeclaw-coordinator-managed-volumes")
                .count(),
            3,
            "Role + RoleBinding names and roleRef"
        );
        assert!(
            !base.contains("managed-volumes"),
            "a render without the component carries no PVC RBAC"
        );
        assert_eq!(render_docs(&rendered).len(), render_docs(&base).len() + 2);
        if components.contains(&"single-namespace") {
            assert!(
                !rendered.contains("\nkind: ClusterRole\n"),
                "the component must not bring cluster-scoped RBAC"
            );
        }
    }
}

// ---- v2 Postgres safety net (docs/specs/2026-11-29-v2-postgres-safety-net.md; deploy/components/postgres-backup) ----

/// Renders a throwaway overlay under e2e/target whose kustomization.yaml is exactly `text` (paths relative to that dir).
fn render_custom_overlay(name: &str, text: &str) -> String {
    render_custom_overlay_with(name, text, &[])
}

/// As `render_custom_overlay`, also writing `(file name, contents)` pairs beside the kustomization (kustomize refuses
/// resource files outside its own directory).
fn render_custom_overlay_with(name: &str, text: &str, extra: &[(&str, &str)]) -> String {
    let id = unique_render_id(name);
    let dir = repo_root().join("e2e/target").join(&id);
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).expect("fixture dir");
    std::fs::write(dir.join("kustomization.yaml"), text).expect("write fixture");
    for (file, contents) in extra {
        std::fs::write(dir.join(file), contents).expect("write fixture file");
    }
    kustomize(&format!("e2e/target/{id}"))
}

fn production_plus(name: &str, components: &[&str]) -> String {
    let mut k = String::from(
        "namespace: pg-ns\nresources:\n  - ../../../deploy/overlays/production\ncomponents:\n",
    );
    for c in components {
        k.push_str(&format!("  - ../../../deploy/components/{c}\n"));
    }
    render_custom_overlay(name, &k)
}

/// The `image:` value of the first container in `doc`.
fn image_of(doc: &str) -> String {
    doc.lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("image: ")
                .map(|s| s.trim_start_matches("- ").to_string())
        })
        .unwrap_or_else(|| panic!("no image in {doc}"))
}

#[test]
fn the_postgres_deployment_is_replaced_by_recreate_in_every_overlay() {
    // One replica on a ReadWriteOnce volume: a surge pod could never start against the same data directory.
    for overlay in [
        "deploy/overlays/production",
        "e2e/manifests",
        "deploy/overlays/single-namespace",
    ] {
        let rendered = kustomize(overlay);
        let doc = deployment_doc(&rendered, "postgres");
        assert!(
            doc.contains("\n  strategy:\n    type: Recreate\n"),
            "{overlay}: the postgres Deployment must use strategy Recreate:\n{doc}"
        );
    }
}

const BACKUP_OBJECTS: [(&str, &str); 4] = [
    ("CronJob", "postgres-backup"),
    ("PersistentVolumeClaim", "postgres-backup"),
    ("ConfigMap", "postgres-backup-scripts"),
    ("NetworkPolicy", "postgres-maintenance-egress"),
];

#[test]
fn postgres_backup_is_opt_in_base_and_production_render_none_of_it() {
    for overlay in ["deploy/base", "deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(overlay);
        assert!(!rendered.contains("kind: CronJob"), "{overlay}");
        for needle in ["postgres-backup", "postgres-maintenance-egress"] {
            assert!(
                !rendered.contains(needle),
                "{overlay} must not render {needle}"
            );
        }
    }
}

#[test]
fn postgres_backup_component_adds_exactly_its_four_objects_with_the_specified_hardening() {
    let plain = production_plus("pgb-base", &[]);
    let rendered = production_plus("pgb", &["postgres-backup"]);
    let docs = render_docs(&rendered);
    assert_eq!(
        docs.len(),
        render_docs(&plain).len() + 4,
        "exactly four added objects"
    );
    for (kind, name) in BACKUP_OBJECTS {
        let d = doc_of(&docs, kind, name).unwrap_or_else(|| panic!("{kind} {name} missing"));
        assert!(
            d.contains("\n  namespace: pg-ns"),
            "{kind} {name} takes the overlay's namespace:\n{d}"
        );
    }

    // The CronJob.
    let cj = doc_of(&docs, "CronJob", "postgres-backup").unwrap();
    for needle in [
        "\n  schedule: 17 2 * * *\n",
        "\n  concurrencyPolicy: Forbid\n",
        "\n  successfulJobsHistoryLimit: 3\n",
        "\n  failedJobsHistoryLimit: 3\n",
        "\n      activeDeadlineSeconds: 3600\n",
        "\n      backoffLimit: 1\n",
        "\n          restartPolicy: Never\n",
        "\n          automountServiceAccountToken: false\n",
        "\n            app: postgres-backup\n",
        "\n            kubeclaw.io/postgres-client: \"true\"\n",
        "\n            kubeclaw.io/postgres-maintenance: \"true\"\n",
        "\n            runAsNonRoot: true\n",
        "\n            runAsUser: 70\n",
        "\n            runAsGroup: 70\n",
        "\n            fsGroup: 70\n",
        "\n              type: RuntimeDefault\n",
        "\n              allowPrivilegeEscalation: false\n",
        "\n              readOnlyRootFilesystem: true\n",
        "\n                drop:\n                - ALL\n",
        "            - /bin/sh\n            - /scripts/backup.sh\n",
        "\n            name: backup\n",
        "\n            - mountPath: /backup\n              name: backup\n",
        "\n            - mountPath: /scripts\n              name: scripts\n              readOnly: true\n",
        "\n            - mountPath: /tmp\n              name: tmp\n",
        "\n              claimName: postgres-backup\n",
        "\n              name: postgres-backup-scripts\n",
        "\n              defaultMode: 292\n",
    ] {
        assert!(format!("{cj}\n").contains(needle), "CronJob lacks {needle:?}:\n{cj}");
    }
    assert!(
        !cj.contains("dnsConfig") && !cj.contains("dnsPolicy"),
        "the pod must not override DNS:\n{cj}"
    );
    for var in [
        "PGPASSWORD",
        "PGUSER",
        "PGDATABASE",
        "PGPORT",
        "HOME",
        "BACKUP_DIR",
        "BACKUP_KEEP",
    ] {
        assert!(
            cj.contains(&format!("- name: {var}\n")),
            "env {var} missing:\n{cj}"
        );
    }
    for (var, value) in [
        ("HOME", "/tmp"),
        ("PGUSER", "kubeclaw"),
        ("PGDATABASE", "kubeclaw"),
        ("BACKUP_DIR", "/backup"),
    ] {
        assert!(
            cj.contains(&format!("- name: {var}\n              value: {value}\n")),
            "env {var} must be {value}:\n{cj}"
        );
    }
    assert!(
        cj.contains("\n          - emptyDir: {}\n            name: tmp\n")
            || cj.contains("\n          - name: tmp\n            emptyDir: {}\n"),
        "the /tmp volume must be an emptyDir:\n{cj}"
    );
    // The test-only knobs of backup.sh are never set by a manifest (a stale BACKUP_TIMESTAMP would misorder the dumps).
    // (The scripts ConfigMap legitimately mentions them in its comments.)
    for d in docs.iter().filter(|d| !d.contains("\nkind: ConfigMap\n")) {
        assert!(
            !d.contains("BACKUP_TIMESTAMP")
                && !d.contains("BACKUP_TEST_MODE")
                && !d.contains("RESTORE_SKIP_PRECHECK"),
            "no manifest may set the test-only backup variables:\n{d}"
        );
    }
    let restore = read_doc("deploy/reference/postgres-restore-job.yaml");
    assert!(
        !restore.contains("BACKUP_TIMESTAMP")
            && !restore.contains("BACKUP_TEST_MODE")
            && !restore.contains("RESTORE_SKIP_PRECHECK"),
        "the restore Job must not set the test-only variables"
    );
    assert!(
        !cj.contains("PGHOST"),
        "PGHOST must stay unset so the script defaults it from POSTGRES_SERVICE_HOST"
    );
    assert!(
        cj.contains("key: password\n") && cj.contains("name: postgres-credentials\n"),
        "{cj}"
    );
    // Same image as the database, byte for byte (pg_dump must not be older than the server).
    assert_eq!(
        image_of(cj),
        image_of(deployment_doc(&rendered, "postgres")),
        "backup image must equal the postgres image"
    );

    // The scripts ConfigMap: fixed name, both scripts.
    let cm = doc_of(&docs, "ConfigMap", "postgres-backup-scripts").unwrap();
    assert!(
        cm.contains("\n  backup.sh: |\n") && cm.contains("\n  restore.sh: |\n"),
        "{cm}"
    );
    assert!(
        top_level_name(cm) == "postgres-backup-scripts",
        "no hash suffix: {cm}"
    );

    // The claim.
    let pvc = doc_of(&docs, "PersistentVolumeClaim", "postgres-backup").unwrap();
    let pvc = format!("{pvc}\n");
    assert!(
        pvc.contains("- ReadWriteOnce\n") && pvc.contains("storage: 20Gi\n"),
        "{pvc}"
    );

    // The policy: one egress rule, one peer, one port, Egress only.
    let np = doc_of(&docs, "NetworkPolicy", "postgres-maintenance-egress").unwrap();
    assert_eq!(rules(np, "egress").len(), 1, "{np}");
    let rule = &rules(np, "egress")[0];
    assert_eq!(rule.matches("podSelector:").count(), 1, "{rule}");
    assert_eq!(
        rule.matches("namespaceSelector").count() + rule.matches("ipBlock").count(),
        0,
        "{rule}"
    );
    assert!(rule.contains("app: postgres\n"), "{rule}");
    assert_eq!(rule.matches("port:").count(), 1, "{rule}");
    assert!(
        rule.contains("port: 5432\n") && rule.contains("protocol: TCP\n"),
        "{rule}"
    );
    let np = format!("{np}\n");
    assert!(
        np.contains("\n  policyTypes:\n  - Egress\n") && !np.contains("- Ingress"),
        "{np}"
    );
    assert!(
        np.contains("kubeclaw.io/postgres-maintenance: \"true\"\n"),
        "{np}"
    );
}

#[test]
fn postgres_backup_component_composes_with_single_namespace_and_keeps_its_policy() {
    let alone = production_plus("pgb-alone", &["postgres-backup"]);
    let rendered = production_plus("pgb-single-ns", &["postgres-backup", "single-namespace"]);
    let docs = render_docs(&rendered);
    for (kind, name) in BACKUP_OBJECTS {
        assert!(
            doc_of(&docs, kind, name).is_some(),
            "{kind} {name} missing under single-namespace"
        );
    }
    assert!(
        !rendered.contains("\nkind: ClusterRole\n"),
        "single-namespace still applies"
    );
    assert_eq!(
        doc_of(&docs, "NetworkPolicy", "postgres-maintenance-egress"),
        doc_of(
            &render_docs(&alone),
            "NetworkPolicy",
            "postgres-maintenance-egress"
        ),
        "single-namespace must not change the maintenance policy"
    );
}

/// Every `defaultMode` in `v`, as found.
fn default_modes(v: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, c) in m {
                if k == "defaultMode" {
                    out.push(c.clone());
                }
                default_modes(c, out);
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|c| default_modes(c, out)),
        _ => {}
    }
}

#[test]
fn the_postgres_backup_manifests_keep_their_field_types_under_a_yaml_1_2_parser() {
    // The e2e test reads the restore Job with serde_yaml (YAML 1.2) and re-serialises it as JSON for kubectl apply. `0444` is an
    // octal integer only to kubectl (YAML 1.1); serde_yaml makes it a string, and the apiserver rejects that. The manifests
    // therefore write defaultMode in decimal (292 = 0444), which means the same under every parser.
    for rel in [
        "deploy/reference/postgres-restore-job.yaml",
        "deploy/components/postgres-backup/cronjob.yaml",
    ] {
        let v: serde_json::Value =
            serde_yaml::from_str(&read_doc(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        support::check_k8s_field_types(&v).unwrap_or_else(|e| panic!("{rel}: {e:#}"));
        let mut modes = Vec::new();
        default_modes(&v, &mut modes);
        assert_eq!(
            modes,
            vec![serde_json::json!(292)],
            "{rel}: the one defaultMode must be the integer 292"
        );
        // And in the JSON the e2e test sends to kubectl.
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.contains("\"defaultMode\":292"), "{rel}: {json}");
    }
    let job: serde_json::Value =
        serde_yaml::from_str(&read_doc("deploy/reference/postgres-restore-job.yaml")).unwrap();
    let pod = &job["spec"]["template"]["spec"];
    assert_eq!(job["spec"]["backoffLimit"], 0);
    assert_eq!(job["spec"]["activeDeadlineSeconds"], 3600);
    for f in ["runAsUser", "runAsGroup", "fsGroup"] {
        assert_eq!(pod["securityContext"][f], 70, "{f}");
    }
    // Env values are strings (a quoted "5432" stays a string; an unquoted number would not).
    for e in pod["containers"][0]["env"].as_array().unwrap() {
        if let Some(v) = e.get("value") {
            assert!(v.is_string(), "env {} must be a string: {v}", e["name"]);
        }
    }
    // The checker itself: an unquoted 0444 must be caught, whatever serde_yaml turns it into.
    let bad: serde_json::Value =
        serde_yaml::from_str("spec:\n  volumes:\n    - configMap:\n        defaultMode: 0444\n")
            .unwrap();
    assert!(
        support::check_k8s_field_types(&bad).is_err(),
        "serde_yaml reads 0444 as {}: the checker must reject it",
        bad["spec"]["volumes"][0]["configMap"]["defaultMode"]
    );
}

#[test]
fn the_restore_job_reference_matches_the_backup_component() {
    let job = read_doc("deploy/reference/postgres-restore-job.yaml");
    // Render it through a throwaway kustomization so the checks run on the parsed, normalised form.
    let rendered = render_custom_overlay_with(
        "pgb-restore",
        "resources:\n  - postgres-restore-job.yaml\n",
        &[("postgres-restore-job.yaml", &job)],
    );
    let comp = production_plus("pgb-for-restore", &["postgres-backup"]);
    let cdocs = render_docs(&comp);
    let cj = doc_of(&cdocs, "CronJob", "postgres-backup").unwrap();
    let pg_image = image_of(deployment_doc(&kustomize("deploy/base"), "postgres"));
    assert_eq!(
        image_of(&rendered),
        pg_image,
        "restore image must equal the postgres image"
    );
    assert!(job.contains("command: [\"/bin/sh\", \"/scripts/restore.sh\"]"));
    assert!(
        rendered.contains("\nkind: Job\n") && rendered.contains("\n  name: postgres-restore\n"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("namespace:") && !rendered.contains("ttlSecondsAfterFinished"),
        "{rendered}"
    );
    for needle in [
        "\n  backoffLimit: 0\n",
        "\n  activeDeadlineSeconds: 3600\n",
        "\n      restartPolicy: Never\n",
        "\n      automountServiceAccountToken: false\n",
        "\n        kubeclaw.io/postgres-client: \"true\"\n",
        "\n        kubeclaw.io/postgres-maintenance: \"true\"\n",
        "\n          name: postgres-backup-scripts\n",
        "\n          claimName: postgres-backup\n",
        "\n          defaultMode: 292\n",
        "\n        - mountPath: /backup\n          name: backup\n          readOnly: true\n",
        "\n        - name: BACKUP_FILE\n          value: CHANGEME\n",
        "        - /bin/sh\n        - /scripts/restore.sh\n",
    ] {
        assert!(
            rendered.contains(needle),
            "restore Job lacks {needle:?}:\n{rendered}"
        );
    }
    assert!(!rendered.contains("dnsConfig") && !rendered.contains("dnsPolicy"));
    // Pod hardening is the CronJob's, line for line.
    for field in [
        "runAsNonRoot: true",
        "runAsUser: 70",
        "runAsGroup: 70",
        "fsGroup: 70",
        "type: RuntimeDefault",
        "allowPrivilegeEscalation: false",
        "readOnlyRootFilesystem: true",
    ] {
        assert!(
            cj.contains(field) && rendered.contains(field),
            "{field} must be on both"
        );
    }
}

/// The external-Postgres overlay shown in docs/INSTALL.md: production with every bundled Postgres object deleted.
const EXTERNAL_POSTGRES_OVERLAY: &str = r#"resources:
  - ../../../deploy/overlays/production
patches:
  - target: {kind: Deployment, name: postgres}
    patch: |-
      $patch: delete
      apiVersion: apps/v1
      kind: Deployment
      metadata:
        name: postgres
  - target: {kind: Service, name: postgres}
    patch: |-
      $patch: delete
      apiVersion: v1
      kind: Service
      metadata:
        name: postgres
  - target: {kind: PersistentVolumeClaim, name: postgres-data}
    patch: |-
      $patch: delete
      apiVersion: v1
      kind: PersistentVolumeClaim
      metadata:
        name: postgres-data
  - target: {kind: NetworkPolicy, name: "postgres-ingress|postgres-egress"}
    patch: |-
      $patch: delete
      apiVersion: networking.k8s.io/v1
      kind: NetworkPolicy
      metadata:
        name: unused
  # The coordinator's egress rule 0 admitted app=postgres pods; point it at the server instead (use your server's address).
  - target: {kind: NetworkPolicy, name: coordinator-egress}
    patch: |-
      - op: replace
        path: /spec/egress/0/to
        value:
          - ipBlock:
              cidr: 192.0.2.10/32
"#;

#[test]
fn an_external_postgres_overlay_deletes_every_bundled_postgres_object_and_keeps_the_tiers() {
    let rendered = render_custom_overlay("external-pg", EXTERNAL_POSTGRES_OVERLAY);
    let docs = render_docs(&rendered);
    for (kind, name) in [
        ("Deployment", "postgres"),
        ("Service", "postgres"),
        ("PersistentVolumeClaim", "postgres-data"),
        ("NetworkPolicy", "postgres-ingress"),
        ("NetworkPolicy", "postgres-egress"),
    ] {
        assert!(
            doc_of(&docs, kind, name).is_none(),
            "{kind} {name} must be deleted"
        );
    }
    for name in ["coordinator", "broker"] {
        assert!(
            doc_of(&docs, "Deployment", name).is_some(),
            "Deployment {name} must remain"
        );
    }
    assert!(
        !rendered.contains("claimName: postgres-data"),
        "no dangling reference to the deleted claim"
    );
    // The coordinator still reads its database URL from the operator's Secret.
    assert!(
        rendered.contains("name: postgres-credentials"),
        "{rendered}"
    );
    // Rule 0 of coordinator-egress now names the server's address, not the bundled pods, and the other rules are untouched.
    let egress = doc_of(&docs, "NetworkPolicy", "coordinator-egress").expect("coordinator-egress");
    let first_rule = egress
        .split("  egress:\n")
        .nth(1)
        .expect("egress rules")
        .split("\n  - ")
        .next()
        .unwrap_or("");
    assert!(
        first_rule.contains("cidr: 192.0.2.10/32"),
        "rule 0 must be the ipBlock:\n{egress}"
    );
    assert!(
        !first_rule.contains("app: postgres"),
        "rule 0 must no longer select the bundled pods:\n{egress}"
    );
    assert!(
        egress.contains("port: 5432"),
        "the port stays 5432:\n{egress}"
    );
}

// ---- v2 self-host quick start (docs/specs/2026-12-01-v2-selfhost-first-run.md Q8; deploy/overlays/quickstart) ----

/// The generated-kustomization shape scripts/quickstart/up.sh writes: the committed overlay, ONE mode component, the four image
/// tags and the replacement that copies the coordinator image into KUBECLAW_WORKSPACE_INIT_IMAGE (images never rewrites an env
/// value). `with_images` false renders the bare overlay + component, placeholders and all.
fn quickstart_render(mode: &str, with_images: bool) -> String {
    let mut k = format!(
        "resources:\n  - ../../../deploy/overlays/quickstart\ncomponents:\n  - ../../../deploy/components/quickstart-{mode}\n"
    );
    if with_images {
        k.push_str(
            "images:\n\
             \x20 - {name: REGISTRY/kubeclaw-broker, newName: kubeclaw-broker, newTag: qs-test}\n\
             \x20 - {name: REGISTRY/kubeclaw-coordinator, newName: kubeclaw-coordinator, newTag: qs-test}\n\
             \x20 - {name: REGISTRY/fake-llm, newName: fake-llm, newTag: qs-test}\n\
             \x20 - {name: REGISTRY/channel-http, newName: channel-http, newTag: qs-test}\n\
             replacements:\n\
             \x20 - source: {kind: Deployment, name: coordinator, fieldPath: \"spec.template.spec.containers.[name=coordinator].image\"}\n\
             \x20   targets:\n\
             \x20     - select: {kind: Deployment, name: coordinator}\n\
             \x20       fieldPaths: [\"spec.template.spec.containers.[name=coordinator].env.[name=KUBECLAW_WORKSPACE_INIT_IMAGE].value\"]\n",
        );
    }
    if mode == "real" {
        // up.sh's own patch: the real mode has no default model id.
        k.push_str(
            "patches:\n  - patch: |-\n      apiVersion: apps/v1\n      kind: Deployment\n      metadata: {name: coordinator}\n      spec:\n        template:\n          spec:\n            containers:\n              - name: coordinator\n                env:\n                  - {name: KUBECLAW_MODEL, value: \"test-model-id\"}\n",
        );
    }
    // Tests run in parallel threads of one process: a counter keeps each fixture directory its own.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    render_custom_overlay(&format!("qs-{mode}-{with_images}-{n}"), &k)
}

/// The `catalog.json` value of the rendered broker-catalog ConfigMap, whether kustomize wrote it as `|` or `|-`.
fn quickstart_catalog_json(rendered: &str) -> serde_json::Value {
    let docs = render_docs(rendered);
    let cm = doc_of(&docs, "ConfigMap", "broker-catalog").expect("broker-catalog ConfigMap");
    let start = cm.find("catalog.json: |").expect("catalog.json key") + "catalog.json: |".len();
    let body = cm[start..].trim_start_matches('-');
    let end = body.find("\nkind:").unwrap_or(body.len());
    serde_json::from_str(&body[..end]).expect("catalog.json block must be valid JSON")
}

#[test]
fn quickstart_overlay_renders_in_both_modes_and_leaves_no_registry_placeholder_once_images_are_set()
{
    for mode in ["demo", "real"] {
        let bare = quickstart_render(mode, false);
        // Positive control: without the images the placeholders ARE there, so the absence below is not vacuous.
        assert!(
            bare.contains("REGISTRY/kubeclaw-broker:CHANGEME"),
            "{mode}: bare render lacks the broker placeholder"
        );
        assert!(
            bare.contains("REGISTRY/channel-http:CHANGEME"),
            "{mode}: bare render lacks the channel placeholder"
        );
        let rendered = quickstart_render(mode, true);
        for needle in ["REGISTRY/", "CHANGEME", ":e2e"] {
            assert!(
                !rendered.contains(needle),
                "{mode}: {needle:?} remains after images are set:\n{rendered}"
            );
        }
        let docs = render_docs(&rendered);
        let coord = doc_of(&docs, "Deployment", "coordinator").expect("coordinator");
        assert_eq!(image_of(coord), "kubeclaw-coordinator:qs-test");
        // The workspace init image follows the coordinator image (the replacement above), not the placeholder.
        assert!(
            coord.contains("name: KUBECLAW_WORKSPACE_INIT_IMAGE\n          value: kubeclaw-coordinator:qs-test"),
            "{mode}: init image not rewritten:\n{coord}"
        );
        assert_eq!(
            image_of(doc_of(&docs, "Deployment", "broker").expect("broker")),
            "kubeclaw-broker:qs-test"
        );
        assert_eq!(
            image_of(doc_of(&docs, "Deployment", "channel-http").expect("channel-http")),
            "channel-http:qs-test"
        );
    }
}

#[test]
fn quickstart_overlay_carries_no_e2e_oidc_wiring_and_no_e2e_namespace() {
    for mode in ["demo", "real"] {
        let rendered = quickstart_render(mode, true);
        for needle in [
            "OIDC",
            "dex",
            "kubeclaw-web",
            "kubeclaw-admin\"",
            "kubeclaw-e2e",
            "kubeclaw.io/e2e",
            "imagePullPolicy: Never",
        ] {
            assert!(
                !rendered.contains(needle),
                "{mode}: found {needle:?} in the quickstart render"
            );
        }
        // The values the production overlay rewrites for the namespace are still there (only the OIDC trio and the admin audience went).
        let docs = render_docs(&rendered);
        let coord = doc_of(&docs, "Deployment", "coordinator").expect("coordinator");
        assert!(coord.contains("name: KUBECLAW_BROKER_ANTHROPIC_BASE_URL\n          value: http://broker.kubeclaw.svc.cluster.local:8443/anthropic"), "{coord}");
        assert!(
            coord.contains("name: KUBECLAW_NAMESPACE\n          value: kubeclaw"),
            "{coord}"
        );
    }
}

#[test]
fn quickstart_marker_configmap_carries_the_label_and_the_mode() {
    for mode in ["demo", "real"] {
        let rendered = quickstart_render(mode, true);
        let docs = render_docs(&rendered);
        let marker = doc_of(&docs, "ConfigMap", "kubeclaw-quickstart").expect("marker ConfigMap");
        assert!(
            marker.contains("kubeclaw.io/quickstart: \"true\""),
            "{marker}"
        );
        assert!(marker.contains(&format!("mode: {mode}\n")), "{marker}");
        assert!(marker.contains("namespace: kubeclaw"), "{marker}");
    }
}

#[test]
fn quickstart_channel_http_pod_has_the_t1_labels_env_and_a_0440_credential_mount() {
    let rendered = quickstart_render("demo", true);
    let docs = render_docs(&rendered);
    let dep = doc_of(&docs, "Deployment", "channel-http").expect("channel-http Deployment");
    // Both labels the T1 policies select, on the pod template (the second occurrence is the template's).
    assert_eq!(
        dep.matches("kubeclaw.io/workload: \"true\"").count(),
        2,
        "{dep}"
    );
    assert_eq!(dep.matches("kubeclaw.io/tier: t1").count(), 2, "{dep}");
    assert!(
        dep.contains("      labels:\n        app: channel-http\n"),
        "{dep}"
    );
    for (k, v) in [
        (
            "KUBECLAW_COORDINATOR_ADDR",
            "http://coordinator.kubeclaw.svc.cluster.local:9000",
        ),
        (
            "KUBECLAW_BLOB_BASE_URL",
            "http://coordinator.kubeclaw.svc.cluster.local:9001",
        ),
        ("KUBECLAW_CHANNEL_INSTANCE_ID", "quickstart"),
        ("KUBECLAW_CHANNEL_TYPE", "http"),
        (
            "KUBECLAW_CHANNEL_CREDENTIAL_FILE",
            "/var/run/kubeclaw/channel/credential",
        ),
        ("KUBECLAW_HTTP_BIND", "0.0.0.0:8081"),
    ] {
        assert!(
            dep.contains(&format!("- name: {k}\n          value: {v}\n")),
            "{k}={v} missing:\n{dep}"
        );
    }
    // Non-root, fsGroup for the Secret, and the Secret mounted 0440 (decimal 288 in rendered YAML), read-only.
    assert!(
        dep.contains("fsGroup: 65532") && dep.contains("runAsNonRoot: true"),
        "{dep}"
    );
    assert!(
        dep.contains("secretName: quickstart-channel-credential")
            && dep.contains("defaultMode: 288"),
        "{dep}"
    );
    assert!(dep.contains("mountPath: /var/run/kubeclaw/channel\n          name: channel-credential\n          readOnly: true"), "{dep}");
    assert!(
        dep.contains("dnsPolicy: None") && dep.contains("10.96.0.53"),
        "{dep}"
    );
    // A ClusterIP Service in front of it, and no other kind of exposure.
    let svc = doc_of(&docs, "Service", "channel-http").expect("channel-http Service");
    assert!(
        svc.contains("type: ClusterIP") && svc.contains("port: 8081"),
        "{svc}"
    );
    assert!(
        !rendered.contains("NodePort")
            && !rendered.contains("LoadBalancer")
            && !rendered.contains("kind: Ingress"),
        "{rendered}"
    );
}

#[test]
fn quickstart_real_mode_egress_policy_excludes_the_cluster_cidrs_and_every_private_range() {
    let rendered = quickstart_render("real", true);
    let docs = render_docs(&rendered);
    let np = doc_of(&docs, "NetworkPolicy", "quickstart-broker-egress-https")
        .expect("quickstart-broker-egress-https");
    assert!(np.contains("matchLabels:\n      app: broker"), "{np}");
    assert!(np.contains("cidr: 0.0.0.0/0"), "{np}");
    assert!(
        np.contains("- 10.244.0.0/16") && np.contains("- 10.96.0.0/12"),
        "{np}"
    );
    // Every non-public range is excepted, not only the cluster's own CIDRs: link-local (cloud metadata), CGNAT and RFC 1918.
    for range in [
        "169.254.0.0/16",
        "100.64.0.0/10",
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
    ] {
        assert!(
            np.contains(&format!("- {range}\n")),
            "{range} must be excepted:\n{np}"
        );
    }
    let excepts = np
        .lines()
        .filter(|l| l.trim_start().starts_with("- ") && l.contains('/') && !l.contains("cidr"))
        .count();
    assert_eq!(excepts, 7, "exactly seven exceptions:\n{np}");
    assert!(
        np.contains("port: 443") && np.matches("port:").count() == 1,
        "only 443:\n{np}"
    );
    // The same two literals the base broker pins as its internal ranges.
    let broker = doc_of(&docs, "Deployment", "broker").expect("broker");
    assert!(broker.contains("10.244.0.0/16,10.96.0.0/12"), "{broker}");
    // Demo mode has no such clause.
    assert!(!quickstart_render("demo", true).contains("quickstart-broker-egress-https"));
}

#[test]
fn quickstart_catalogs_hold_exactly_the_gateway_and_anthropic_entries_and_parse_with_the_broker() {
    for (mode, host, port) in [
        ("demo", "fake-llm.kubeclaw.svc.cluster.local", 8080u16),
        ("real", "api.anthropic.com", 443),
    ] {
        let rendered = quickstart_render(mode, true);
        let json = quickstart_catalog_json(&rendered);
        let catalog = Catalog::from_json(&json)
            .unwrap_or_else(|e| panic!("{mode}: catalog rejected by the broker: {e:#}"));
        let mut ids: Vec<&str> = catalog.entries.iter().map(|e| e.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["anthropic", "kubeclaw-gateway"], "{mode}");
        let entries = json["entries"].as_array().expect("entries");
        let anthropic = entries.iter().find(|e| e["id"] == "anthropic").unwrap();
        assert_eq!(anthropic["host"], host, "{mode}");
        assert_eq!(anthropic["port"], port, "{mode}");
        let gateway = entries
            .iter()
            .find(|e| e["id"] == "kubeclaw-gateway")
            .unwrap();
        assert_eq!(gateway["host"], "coordinator.kubeclaw.svc.cluster.local");
        assert_eq!(gateway["port"], 9003);
        if mode == "real" {
            assert_eq!(anthropic["scheme"], "https");
            assert_eq!(
                anthropic["position"],
                serde_json::json!({"type": "header", "name": "x-api-key"})
            );
            assert_eq!(
                anthropic["credential_ref"],
                serde_json::json!({"kind": "Secret", "name": "broker-credentials", "key": "anthropic-api-key"})
            );
        } else {
            assert_eq!(anthropic["scheme"], "http");
            assert!(
                anthropic.get("credential_ref").is_none(),
                "the demo entry holds no credential"
            );
        }
    }
}

#[test]
fn quickstart_fake_llm_exists_only_in_demo_mode_and_the_demo_model_is_the_fakes() {
    let demo = quickstart_render("demo", true);
    let docs = render_docs(&demo);
    let llm = doc_of(&docs, "Deployment", "fake-llm").expect("demo fake-llm Deployment");
    assert!(llm.contains("image: fake-llm:qs-test"), "{llm}");
    assert!(
        llm.contains("runAsNonRoot: true") && llm.contains("readOnlyRootFilesystem: true"),
        "{llm}"
    );
    assert!(
        !llm.contains("kubeclaw.io/workload"),
        "an upstream behind the broker is not a workload pod:\n{llm}"
    );
    assert!(doc_of(&docs, "Service", "fake-llm").is_some());
    let egress = doc_of(&docs, "NetworkPolicy", "quickstart-broker-egress-fake-llm")
        .expect("broker egress to fake-llm");
    assert!(
        egress.contains("app: broker")
            && egress.contains("app: fake-llm")
            && egress.contains("port: 8080"),
        "{egress}"
    );
    let coord = doc_of(&docs, "Deployment", "coordinator").expect("coordinator");
    assert!(
        coord.contains("name: KUBECLAW_MODEL\n          value: claude-3-5-sonnet-fake"),
        "{coord}"
    );
    // Only the broker reaches the model, and only on its port.
    let ingress = doc_of(&docs, "NetworkPolicy", "quickstart-fake-llm-ingress")
        .expect("fake-llm ingress policy");
    assert!(
        ingress.contains("- Ingress") && !ingress.contains("- Egress"),
        "{ingress}"
    );
    assert!(
        ingress.contains("podSelector:\n    matchLabels:\n      app: fake-llm"),
        "{ingress}"
    );
    assert!(
        ingress.contains("- podSelector:\n        matchLabels:\n          app: broker")
            && ingress.matches("podSelector:").count() == 2,
        "{ingress}"
    );
    assert!(
        ingress.contains("port: 8080") && ingress.matches("port:").count() == 1,
        "{ingress}"
    );

    let real = quickstart_render("real", true);
    assert!(
        !real.contains("fake-llm"),
        "fake-llm must not appear in real mode"
    );
    let coord = doc_of(&render_docs(&real), "Deployment", "coordinator")
        .map(str::to_string)
        .expect("coordinator");
    assert!(
        !coord.contains("claude-3-5-sonnet-fake"),
        "real mode has no default model id:\n{coord}"
    );
}

// ---- one install per tenant, several per cluster (docs/specs/2026-12-03-v2-multi-install.md) ----
//
// Each fixture copies a directory of the tree under e2e/target (git-ignored): kustomize wants the replacements and the namespace
// in the SAME kustomization, so a tenant overlay is a COPY of deploy/overlays/production, as INSTALL documents.

use serde_yaml::Value;
use std::collections::BTreeSet;

/// A throwaway `e2e/target/render-<name>-<pid>/<name>/` copy (removed on drop); the parent holds the thin layer above it.
struct TenantDir {
    _guard: RemoveDir,
    id: String,
    name: String,
}

impl TenantDir {
    fn new(name: &str) -> TenantDir {
        let id = unique_render_id(name);
        let root = repo_root().join("e2e/target").join(&id);
        let guard = RemoveDir(root.clone());
        std::fs::create_dir_all(root.join(name)).expect("fixture dir");
        TenantDir {
            _guard: guard,
            id,
            name: name.to_string(),
        }
    }

    fn path(&self) -> std::path::PathBuf {
        repo_root()
            .join("e2e/target")
            .join(&self.id)
            .join(&self.name)
    }

    fn copy_rel(&self) -> String {
        format!("e2e/target/{}/{}", self.id, self.name)
    }

    fn root_rel(&self) -> String {
        format!("e2e/target/{}", self.id)
    }

    fn edit(&self, file: &str, from: &str, to: &str) {
        let p = self.path().join(file);
        let text = std::fs::read_to_string(&p).expect("fixture file");
        assert!(text.contains(from), "{file} lacks {from:?}");
        std::fs::write(&p, text.replace(from, to)).expect("write fixture file");
    }

    /// Writes `<root>/kustomization.yaml` above the copy, including `components`, and renders it. The layer sets `namespace:` itself
    /// (INSTALL "With kustomize", step 4): a component's objects take the namespace of the kustomization that includes them, so
    /// without it they would land in whatever namespace kubectl defaults to. The render must put EVERY namespaced object in `namespace`.
    fn layer(&self, namespace: &str, components: &[&str]) -> String {
        let mut k = format!(
            "namespace: {namespace}\nresources:\n  - {}\ncomponents:\n",
            self.name
        );
        for c in components {
            k.push_str(&format!("  - ../../../deploy/components/{c}\n"));
        }
        let root = repo_root().join("e2e/target").join(&self.id);
        std::fs::write(root.join("kustomization.yaml"), k).expect("write layer");
        let rendered = kustomize(&self.root_rel());
        assert_layer_namespace(&yaml_docs(&rendered), namespace);
        rendered
    }

    fn render(&self) -> String {
        kustomize(&self.copy_rel())
    }
}

/// Every namespaced object of a layered render carries `namespace` (the cluster-scoped kinds have none).
fn assert_layer_namespace(docs: &[Value], namespace: &str) {
    let cluster_scoped = ["Namespace", "ClusterRole", "ClusterRoleBinding"];
    let mut checked = 0;
    for d in docs {
        let kind = str_at(d, &["kind"]);
        if cluster_scoped.contains(&kind) {
            continue;
        }
        let name = str_at(d, &["metadata", "name"]);
        assert_eq!(
            d["metadata"]["namespace"].as_str(),
            Some(namespace),
            "{kind}/{name} is not in the install namespace {namespace}"
        );
        checked += 1;
    }
    assert!(checked > 30, "only {checked} namespaced objects checked");
}

fn copy_files(src: &str, dst: &std::path::Path) {
    for e in std::fs::read_dir(repo_root().join(src)).expect("source dir") {
        let e = e.expect("entry");
        if e.file_type().expect("type").is_file() {
            std::fs::copy(e.path(), dst.join(e.file_name())).expect("copy");
        }
    }
}

/// A copy of `deploy/overlays/production` for the install `namespace` with its own two DNS addresses.
fn tenant_copy(name: &str, namespace: &str, restricted: &str, broker: &str) -> TenantDir {
    let dir = TenantDir::new(name);
    copy_files("deploy/overlays/production", &dir.path());
    dir.edit(
        "kustomization.yaml",
        "\nnamespace: kubeclaw\n",
        &format!("\nnamespace: {namespace}\n"),
    );
    dir.edit(
        "kustomization.yaml",
        "../../base",
        "../../../../deploy/base",
    );
    dir.edit(
        "install-network.yaml",
        "restricted_dns_ip: 10.96.0.53",
        &format!("restricted_dns_ip: {restricted}"),
    );
    dir.edit(
        "install-network.yaml",
        "broker_dns_ip: 10.96.0.54",
        &format!("broker_dns_ip: {broker}"),
    );
    dir
}

/// The documented catalog patch (INSTALL step 8): the base catalog with `.kubeclaw.svc.` naming `namespace`.
fn catalog_patch(namespace: &str) -> String {
    let json = extract_catalog_json(&kustomize("deploy/overlays/production"));
    let text = serde_json::to_string_pretty(&json)
        .expect("catalog json")
        .replace(".kubeclaw.svc.", &format!(".{namespace}.svc."));
    let body: String = text.lines().map(|l| format!("    {l}\n")).collect();
    format!("apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: broker-catalog\ndata:\n  catalog.json: |\n{body}")
}

fn patched_tenant(namespace: &str, restricted: &str, broker: &str) -> TenantDir {
    let dir = tenant_copy(namespace, namespace, restricted, broker);
    std::fs::write(
        dir.path().join("catalog-patch.yaml"),
        catalog_patch(namespace),
    )
    .expect("patch");
    dir.edit(
        "kustomization.yaml",
        "patches:\n",
        "patches:\n  - path: catalog-patch.yaml\n",
    );
    dir
}

fn yaml_docs(rendered: &str) -> Vec<Value> {
    rendered
        .split("\n---\n")
        .map(|d| serde_yaml::from_str::<Value>(d).expect("a rendered document parses"))
        .filter(|v| !v.is_null())
        .collect()
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    let mut cur = v;
    for p in path {
        cur = match p.parse::<usize>() {
            Ok(i) => &cur[i],
            Err(_) => &cur[*p],
        };
    }
    cur.as_str()
        .unwrap_or_else(|| panic!("no string at {path:?} in {v:?}"))
}

fn find<'a>(docs: &'a [Value], kind: &str, name: &str) -> &'a Value {
    docs.iter()
        .find(|d| d["kind"] == kind && d["metadata"]["name"] == name)
        .unwrap_or_else(|| panic!("no {kind}/{name} in the render"))
}

fn names_of(docs: &[Value], kinds: &[&str]) -> BTreeSet<String> {
    docs.iter()
        .filter(|d| kinds.iter().any(|k| d["kind"] == *k))
        .map(|d| {
            format!(
                "{}/{}",
                str_at(d, &["kind"]),
                str_at(d, &["metadata", "name"])
            )
        })
        .collect()
}

fn cluster_names(docs: &[Value]) -> BTreeSet<String> {
    names_of(docs, &["ClusterRole", "ClusterRoleBinding"])
}

fn cluster_ips(docs: &[Value]) -> BTreeSet<String> {
    docs.iter()
        .filter_map(|d| d["spec"]["clusterIP"].as_str().map(str::to_string))
        .filter(|ip| ip != "None")
        .collect()
}

fn container_env(deploy: &Value, name: &str) -> String {
    let envs = deploy["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_sequence()
        .expect("env");
    let e = envs
        .iter()
        .find(|e| e["name"] == name)
        .unwrap_or_else(|| panic!("no env {name}"));
    str_at(e, &["value"]).to_string()
}

/// Every place the two install-network addresses reach: both Services, both nameservers, and the coordinator's env.
fn assert_fan_out(docs: &[Value], namespace: &str, restricted: &str, broker: &str) {
    let coord = find(docs, "Deployment", "coordinator");
    let brk = find(docs, "Deployment", "broker");
    assert_eq!(
        str_at(
            find(docs, "Service", "restricted-dns"),
            &["spec", "clusterIP"]
        ),
        restricted
    );
    assert_eq!(
        str_at(find(docs, "Service", "broker-dns"), &["spec", "clusterIP"]),
        broker
    );
    let ns0 = ["spec", "template", "spec", "dnsConfig", "nameservers", "0"];
    assert_eq!(
        str_at(coord, &ns0),
        restricted,
        "{namespace}: coordinator nameserver"
    );
    assert_eq!(str_at(brk, &ns0), broker, "{namespace}: broker nameserver");
    assert_eq!(
        container_env(coord, "KUBECLAW_RESTRICTED_DNS_IP"),
        restricted
    );
}

fn namespace_selectors(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Mapping(m) => {
            for (k, val) in m {
                if k.as_str() == Some("namespaceSelector") {
                    out.push(val.clone());
                }
                namespace_selectors(val, out);
            }
        }
        Value::Sequence(s) => s.iter().for_each(|x| namespace_selectors(x, out)),
        _ => {}
    }
}

fn assert_no_default_install_residue(rendered: &str, who: &str) {
    for needle in [
        ".kubeclaw.svc.",
        "namespace: kubeclaw\n",
        "kubeclaw-install-network",
        "10.96.0.53",
        "10.96.0.54",
    ] {
        assert!(
            !rendered.contains(needle),
            "{who}: the render still holds {needle:?}"
        );
    }
}

#[test]
fn the_default_tenant_copy_renders_byte_identically_to_production() {
    let copy = tenant_copy("default-copy", "kubeclaw", "10.96.0.53", "10.96.0.54");
    assert_eq!(copy.render(), kustomize("deploy/overlays/production"));
}

#[test]
fn production_cluster_scoped_names_keep_the_kubeclaw_prefix() {
    let docs = yaml_docs(&kustomize("deploy/overlays/production"));
    let want: BTreeSet<String> = [
        "ClusterRole/kubeclaw-broker-dns",
        "ClusterRole/kubeclaw-restricted-dns",
        "ClusterRoleBinding/kubeclaw-broker-dns",
        "ClusterRoleBinding/kubeclaw-restricted-dns",
        "ClusterRoleBinding/kubeclaw-coordinator-auth-delegator",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(cluster_names(&docs), want);
    let binding = find(
        &docs,
        "ClusterRoleBinding",
        "kubeclaw-coordinator-auth-delegator",
    );
    assert_eq!(
        str_at(binding, &["roleRef", "name"]),
        "system:auth-delegator"
    );
}

#[test]
fn two_installs_share_no_cluster_scoped_name_no_clusterip_and_no_cross_namespace_peer() {
    let a = patched_tenant("tenant-a", "10.96.1.53", "10.96.1.54");
    let b = patched_tenant("tenant-b", "10.96.2.53", "10.96.2.54");
    let (ra, rb) = (a.render(), b.render());
    for (r, ns) in [(&ra, "tenant-a"), (&rb, "tenant-b")] {
        assert_no_default_install_residue(r, ns);
    }
    let (da, db) = (yaml_docs(&ra), yaml_docs(&rb));
    let derived = |ns: &str| -> BTreeSet<String> {
        ["ClusterRole/", "ClusterRoleBinding/"]
            .iter()
            .flat_map(|k| {
                ["broker-dns", "restricted-dns", "coordinator-auth-delegator"]
                    .map(|s| format!("{k}{ns}-{s}"))
            })
            .filter(|n| !n.starts_with("ClusterRole/") || !n.ends_with("auth-delegator"))
            .collect()
    };
    assert_eq!(cluster_names(&da), derived("tenant-a"));
    assert_eq!(cluster_names(&db), derived("tenant-b"));
    assert!(cluster_names(&da).is_disjoint(&cluster_names(&db)));
    assert!(
        cluster_ips(&da).is_disjoint(&cluster_ips(&db)),
        "{:?} {:?}",
        cluster_ips(&da),
        cluster_ips(&db)
    );
    for (docs, ns) in [(&da, "tenant-a"), (&db, "tenant-b")] {
        let binding = find(
            docs,
            "ClusterRoleBinding",
            &format!("{ns}-coordinator-auth-delegator"),
        );
        assert_eq!(
            str_at(binding, &["roleRef", "name"]),
            "system:auth-delegator"
        );
    }
    assert_fan_out(&da, "tenant-a", "10.96.1.53", "10.96.1.54");
    assert_fan_out(&db, "tenant-b", "10.96.2.53", "10.96.2.54");
    let label =
        serde_yaml::from_str::<Value>("matchLabels:\n  kubeclaw.io/capability-namespace: \"true\"")
            .unwrap();
    for docs in [&da, &db] {
        let mut sels = Vec::new();
        docs.iter().for_each(|d| namespace_selectors(d, &mut sels));
        assert!(
            !sels.is_empty() && sels.iter().all(|s| *s == label),
            "{sels:?}"
        );
    }
}

#[test]
fn the_catalog_keeps_the_default_namespace_until_the_documented_patch_is_applied() {
    // Positive control for the two-install test: a copy WITHOUT the INSTALL step 8 patch still names `.kubeclaw.svc.` twice (a
    // replacement cannot reach inside a JSON string), and the patched one names none.
    let bare = tenant_copy("bare", "tenant-a", "10.96.1.53", "10.96.1.54").render();
    assert_eq!(
        bare.matches(".kubeclaw.svc.").count(),
        2,
        "only the catalog's two hosts"
    );
    let patched = patched_tenant("tenant-a", "10.96.1.53", "10.96.1.54").render();
    assert_eq!(
        patched.matches(".tenant-a.svc.").count(),
        bare.matches(".tenant-a.svc.").count() + 2
    );
    assert!(!patched.contains(".kubeclaw.svc."));
}

fn policy_docs(rendered: &str) -> Vec<Value> {
    yaml_docs(rendered)
        .into_iter()
        .filter(|d| d["kind"] == "NetworkPolicy")
        .collect()
}

#[test]
fn no_base_ingress_rule_is_open_and_the_two_isolation_policies_are_exact() {
    let policies = policy_docs(&kustomize("deploy/overlays/production"));
    // 12 before `restricted-dns-ingress` (T3) joined them.
    assert_eq!(policies.len(), 13);
    for p in &policies {
        let name = str_at(p, &["metadata", "name"]);
        for rule in p["spec"]["ingress"].as_sequence().into_iter().flatten() {
            let from = rule["from"].as_sequence();
            assert!(
                from.is_some_and(|f| !f.is_empty()),
                "{name}: an ingress rule without `from` admits every source"
            );
        }
        let mut sels = Vec::new();
        namespace_selectors(p, &mut sels);
        let empty = Value::Mapping(Default::default());
        assert!(
            sels.iter().all(|s| *s != empty),
            "{name}: namespaceSelector: {{}} admits every namespace"
        );
    }
    let broker = find(&policies, "NetworkPolicy", "broker-ingress");
    let want_rule: Value = serde_yaml::from_str(
        "from:\n  - podSelector: {}\n  - namespaceSelector:\n      matchLabels:\n        kubeclaw.io/capability-namespace: \"true\"\n    podSelector:\n      matchLabels:\n        kubeclaw.io/role: capability\nports:\n  - protocol: TCP\n    port: 8443\n",
    )
    .unwrap();
    assert_eq!(broker["spec"]["ingress"][0], want_rule);
    let dns = find(&policies, "NetworkPolicy", "restricted-dns-ingress");
    let want: Value = serde_yaml::from_str(
        "podSelector:\n  matchLabels:\n    app: restricted-dns\npolicyTypes: [Ingress]\ningress:\n  - from:\n      - podSelector: {}\n    ports:\n      - protocol: UDP\n        port: 53\n      - protocol: TCP\n        port: 53\n",
    )
    .unwrap();
    assert_eq!(dns["spec"], want);
}

#[test]
fn single_namespace_above_a_tenant_copy_has_no_cluster_scoped_object_and_the_tenant_zone() {
    let dir = tenant_copy("single", "tenant-a", "10.96.1.53", "10.96.1.54");
    let docs = yaml_docs(&dir.layer("tenant-a", &["single-namespace"]));
    assert!(
        cluster_names(&docs).is_empty(),
        "{:?}",
        cluster_names(&docs)
    );
    for cm in ["restricted-dns-corefile", "broker-dns-corefile"] {
        let corefile = str_at(find(&docs, "ConfigMap", cm), &["data", "Corefile"]);
        assert!(
            corefile.starts_with("tenant-a.svc.cluster.local:53"),
            "{cm}: {corefile}"
        );
    }
}

fn broker_secret_namespaces(docs: &[Value]) -> (String, String) {
    let broker = find(docs, "Deployment", "broker");
    (
        container_env(broker, "KUBECLAW_SECRETS_NAMESPACE"),
        container_env(broker, "KUBECLAW_SECRETS_EXTERNAL_NAMESPACE"),
    )
}

#[test]
fn the_secret_backend_component_names_the_tenant_secret_namespaces_only_from_a_layer_above() {
    let dir = tenant_copy("secrets", "tenant-a", "10.96.1.53", "10.96.1.54");
    let docs = yaml_docs(&dir.layer("tenant-a", &["secret-backend-kubernetes"]));
    // the objects the component ADDS (no namespace of their own) land in the tenant namespace only because the layer sets one
    for (kind, name) in [
        ("ServiceAccount", "broker"),
        ("NetworkPolicy", "broker-egress-kube-api"),
        ("CiliumNetworkPolicy", "broker-egress-apiserver"),
    ] {
        assert_eq!(
            str_at(find(&docs, kind, name), &["metadata", "namespace"]),
            "tenant-a",
            "{kind}/{name}"
        );
    }
    assert_eq!(
        broker_secret_namespaces(&docs),
        (
            "tenant-a-secrets".into(),
            "tenant-a-secrets-external".into()
        )
    );
    let default = TenantDir::new("secrets-default");
    std::fs::write(
        default.path().with_file_name("kustomization.yaml"),
        "resources:\n  - ../../../deploy/overlays/production\ncomponents:\n  - ../../../deploy/components/secret-backend-kubernetes\n",
    )
    .expect("layer");
    let docs = yaml_docs(&kustomize(&default.root_rel()));
    assert_eq!(
        broker_secret_namespaces(&docs),
        (
            "kubeclaw-secrets".into(),
            "kubeclaw-secrets-external".into()
        )
    );
    let docs = yaml_docs(&kustomize("e2e/manifests"));
    assert_eq!(
        broker_secret_namespaces(&docs),
        (
            "kubeclaw-secrets".into(),
            "kubeclaw-secrets-external".into()
        )
    );
}

fn secret_namespaces_for(name: &str, namespace: &str) -> Vec<Value> {
    let dir = TenantDir::new(name);
    copy_files("deploy/secret-namespaces", &dir.path());
    dir.edit(
        "install-namespace.yaml",
        "namespace: kubeclaw\n",
        &format!("namespace: {namespace}\n"),
    );
    yaml_docs(&dir.render())
}

#[test]
fn secret_namespaces_render_per_install_namespace() {
    let default = yaml_docs(&kustomize("deploy/secret-namespaces"));
    assert_eq!(
        names_of(&default, &["Namespace"]),
        [
            "Namespace/kubeclaw-secrets",
            "Namespace/kubeclaw-secrets-external"
        ]
        .map(String::from)
        .into()
    );
    assert_eq!(
        names_of(
            &secret_namespaces_for("sn-default", "kubeclaw"),
            &["Namespace", "Role", "RoleBinding"]
        ),
        names_of(&default, &["Namespace", "Role", "RoleBinding"])
    );
    let (a, b) = (
        secret_namespaces_for("sn-a", "tenant-a"),
        secret_namespaces_for("sn-b", "tenant-b"),
    );
    assert_eq!(
        names_of(&a, &["Namespace"]),
        [
            "Namespace/tenant-a-secrets",
            "Namespace/tenant-a-secrets-external"
        ]
        .map(String::from)
        .into()
    );
    let kinds = ["Namespace", "Role", "RoleBinding"];
    assert!(names_of(&a, &kinds).is_disjoint(&names_of(&b, &kinds)));
    for d in a
        .iter()
        .filter(|d| d["kind"] == "Role" || d["kind"] == "RoleBinding")
    {
        let ns = str_at(d, &["metadata", "namespace"]);
        assert!(
            ns == "tenant-a-secrets" || ns == "tenant-a-secrets-external",
            "{ns}"
        );
    }
    let binding = a
        .iter()
        .find(|d| d["kind"] == "RoleBinding")
        .expect("a RoleBinding");
    assert_eq!(str_at(binding, &["subjects", "0", "namespace"]), "tenant-a");
    assert!(str_at(binding, &["roleRef", "name"]).starts_with("tenant-a-"));
    // Neither tenant's derived namespace is the other tenant's install namespace.
    let derived: BTreeSet<String> = names_of(&a, &["Namespace"])
        .union(&names_of(&b, &["Namespace"]))
        .cloned()
        .collect();
    assert!(!derived.contains("Namespace/tenant-a") && !derived.contains("Namespace/tenant-b"));
}

fn deployer_for(name: &str, namespace: &str) -> Vec<Value> {
    let dir = TenantDir::new(name);
    copy_files("deploy/reference/deployer", &dir.path());
    dir.edit(
        "install-namespace.yaml",
        "namespace: kubeclaw\n",
        &format!("namespace: {namespace}\n"),
    );
    yaml_docs(&dir.render())
}

fn resource_names(docs: &[Value], resource: &str) -> Vec<String> {
    let role = docs
        .iter()
        .find(|d| d["kind"] == "ClusterRole")
        .expect("the deployer ClusterRole");
    role["rules"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter(|r| r["resources"][0] == resource)
        .flat_map(|r| {
            r["resourceNames"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_string())
        })
        .collect()
}

#[test]
fn the_deployer_reference_renders_per_install_namespace() {
    let default = yaml_docs(&kustomize("deploy/reference/deployer"));
    assert_eq!(resource_names(&default, "namespaces"), ["kubeclaw"]);
    assert_eq!(
        resource_names(&default, "clusterroles"),
        ["kubeclaw-restricted-dns", "kubeclaw-broker-dns"]
    );
    let a = deployer_for("deployer-a", "tenant-a");
    assert_eq!(
        cluster_names(&a),
        [
            "ClusterRole/tenant-a-deployer",
            "ClusterRoleBinding/tenant-a-deployer"
        ]
        .map(String::from)
        .into()
    );
    assert_eq!(resource_names(&a, "namespaces"), ["tenant-a"]);
    assert_eq!(
        resource_names(&a, "clusterroles"),
        ["tenant-a-restricted-dns", "tenant-a-broker-dns"]
    );
    assert_eq!(
        resource_names(&a, "clusterrolebindings"),
        [
            "tenant-a-restricted-dns",
            "tenant-a-broker-dns",
            "tenant-a-coordinator-auth-delegator"
        ]
    );
    assert_eq!(
        str_at(
            find(&a, "ClusterRoleBinding", "tenant-a-deployer"),
            &["roleRef", "name"]
        ),
        "tenant-a-deployer"
    );
    for kind in ["Role", "RoleBinding"] {
        assert_eq!(
            str_at(
                find(&a, kind, "kubeclaw-deployer"),
                &["metadata", "namespace"]
            ),
            "tenant-a"
        );
    }
}

#[test]
fn quickstart_channel_follows_the_install_network_configmap() {
    let dir = tenant_copy("qs", "tenant-a", "10.96.1.53", "10.96.1.54");
    let docs = yaml_docs(&dir.layer("tenant-a", &["quickstart-channel"]));
    let channel = find(&docs, "Deployment", "channel-http");
    assert_eq!(
        str_at(
            channel,
            &["spec", "template", "spec", "dnsConfig", "nameservers", "0"]
        ),
        "10.96.1.53"
    );
    let docs = yaml_docs(&kustomize("deploy/overlays/quickstart"));
    let channel = find(&docs, "Deployment", "channel-http");
    assert_eq!(
        str_at(
            channel,
            &["spec", "template", "spec", "dnsConfig", "nameservers", "0"]
        ),
        "10.96.0.53"
    );
}

/// S6-2: the reference proxy for an outside client forwards only the two API prefixes to the coordinator's admin port and answers 404 to
/// everything else (notably `/admin/*` and `/v1/session`), carries the admin-client label, and pins its image tag.
#[test]
fn the_agent_run_api_reference_proxy_forwards_only_its_two_prefixes_and_is_an_admin_client() {
    let docs = yaml_docs(&kustomize("deploy/reference/agent-run-api-proxy"));
    let deployment = find(&docs, "Deployment", "agent-run-api-proxy");
    let tmpl = &deployment["spec"]["template"];
    assert_eq!(
        str_at(tmpl, &["metadata", "labels", "kubeclaw.io/admin-client"]),
        "true",
        "the label the coordinator's 9002 ingress rule admits"
    );
    assert!(
        tmpl["metadata"]["labels"]
            .get("kubeclaw.io/workload")
            .is_none(),
        "not a tier workload pod"
    );
    let image = str_at(tmpl, &["spec", "containers", "0", "image"]);
    assert!(
        image.starts_with("nginx:1.27") && !image.ends_with(":latest"),
        "{image}"
    );
    assert_eq!(
        find(&docs, "Service", "agent-run-api-proxy")["spec"]["ports"][0]["targetPort"],
        8080
    );
    let np = find(&docs, "NetworkPolicy", "agent-run-api-proxy");
    assert_eq!(np["spec"]["ingress"][0]["ports"][0]["port"], 8080);
    assert_eq!(
        np["spec"]["egress"][0]["ports"][0]["port"], 9002,
        "egress to the coordinator's admin port only"
    );

    // The nginx config: every `proxy_pass` sits in a location of exactly the two prefixes; the default location is a 404.
    let cm = docs
        .iter()
        .find(|d| {
            d["kind"] == "ConfigMap"
                && str_at(d, &["metadata", "name"]).starts_with("agent-run-api-proxy-nginx")
        })
        .expect("the nginx ConfigMap");
    let conf = str_at(cm, &["data", "nginx.conf"]);
    let mut forwarded: Vec<String> = vec![];
    let mut current = String::new();
    let mut default_denies = false;
    let mut in_default = false;
    for line in conf.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("location ") {
            current = rest.trim_end_matches('{').trim().to_string();
            in_default = current == "/";
        }
        if line.starts_with("proxy_pass") {
            assert!(
                line.starts_with("proxy_pass http://coordinator:9002;"),
                "{line}"
            );
            forwarded.push(current.clone());
        }
        if in_default && line == "return 404;" {
            default_denies = true;
        }
    }
    assert_eq!(
        forwarded,
        [
            "= /v1/agent-runs",
            "^~ /v1/agent-runs/",
            "= /v1/approvals",
            "^~ /v1/approvals/",
            "= /v1/session"
        ],
        "exact and slash-prefix locations only, so /v1/agent-runsX is a 404: {conf}"
    );
    assert!(
        default_denies,
        "the `location /` block must be a default deny:\n{conf}"
    );
    // `/v1/session` is forwarded for GET only (discovery); login and logout stay a 404.
    assert!(
        conf.contains("location = /v1/session {\n            if ($request_method != GET) {\n                return 404;"),
        "`/v1/session` is GET only:\n{conf}"
    );
    assert!(
        !conf.contains("location ^~ /admin") && !conf.contains("location /admin"),
        "/admin must not be routed"
    );
    assert!(
        conf.contains("%2e") && conf.contains("return 404;"),
        "encoded and dot-segment paths are refused"
    );
}

// ---- v2 egress visibility E3: the opt-in Cilium flow reader (deploy/components/hubble-egress) ----
//
// The component patches the coordinator, so it renders over the production overlay from a layer ABOVE the one that sets `namespace:`
// (its own objects live in `kubeclaw-flow-reader`, which a `namespace:` in the including layer would overwrite).

fn flow_reader_layer(components: &[&str]) -> String {
    let mut k = String::from("resources:\n  - ../../../deploy/overlays/production\ncomponents:\n");
    for c in components {
        k.push_str(&format!("  - ../../../deploy/components/{c}\n"));
    }
    k
}

fn try_render_layer(name: &str, text: &str) -> Result<String, String> {
    let id = unique_render_id(name);
    let dir = repo_root().join("e2e/target").join(&id);
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).expect("fixture dir");
    std::fs::write(dir.join("kustomization.yaml"), text).expect("write fixture");
    let out = support::kubectl_cmd()
        .args(["kustomize", &format!("e2e/target/{id}")])
        .current_dir(repo_root())
        .output()
        .expect("spawn kubectl kustomize");
    if out.status.success() {
        Ok(String::from_utf8(out.stdout).expect("utf-8"))
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

fn flow_reader_docs() -> Vec<Value> {
    yaml_docs(
        &try_render_layer("flow-reader", &flow_reader_layer(&["hubble-egress"]))
            .expect("the component renders"),
    )
}

#[test]
fn the_flow_reader_component_renders_its_namespace_account_role_and_daemonset() {
    let docs = flow_reader_docs();
    let ns = find(&docs, "Namespace", "kubeclaw-flow-reader");
    for (k, v) in [
        ("pod-security.kubernetes.io/enforce", "privileged"),
        ("pod-security.kubernetes.io/audit", "privileged"),
        ("pod-security.kubernetes.io/warn", "privileged"),
    ] {
        assert_eq!(str_at(ns, &["metadata", "labels", k]), v);
    }
    let sa = find(&docs, "ServiceAccount", "kubeclaw-flow-reader");
    assert_eq!(
        str_at(sa, &["metadata", "namespace"]),
        "kubeclaw-flow-reader"
    );
    // The Role: `get` on pods in the KubeClaw namespace and nothing else; no ClusterRole.
    let role = find(&docs, "Role", "kubeclaw-flow-reader");
    assert_eq!(str_at(role, &["metadata", "namespace"]), "kubeclaw");
    let rules = role["rules"].as_sequence().expect("rules");
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert_eq!(
        rules[0]["resources"],
        serde_yaml::from_str::<Value>("[pods]").unwrap()
    );
    assert_eq!(
        rules[0]["verbs"],
        serde_yaml::from_str::<Value>("[get]").unwrap()
    );
    let binding = find(&docs, "RoleBinding", "kubeclaw-flow-reader");
    assert_eq!(str_at(binding, &["metadata", "namespace"]), "kubeclaw");
    assert_eq!(
        str_at(binding, &["subjects", "0", "name"]),
        "kubeclaw-flow-reader"
    );
    assert_eq!(
        str_at(binding, &["subjects", "0", "namespace"]),
        "kubeclaw-flow-reader"
    );
    assert!(
        !cluster_names(&docs)
            .iter()
            .any(|n| n.contains("flow-reader")),
        "no cluster-scoped RBAC for the reader"
    );
}

#[test]
fn the_flow_reader_daemonset_is_hardened_and_mounts_only_the_hubble_socket() {
    let docs = flow_reader_docs();
    let ds = find(&docs, "DaemonSet", "kubeclaw-flow-reader");
    assert_eq!(
        str_at(ds, &["metadata", "namespace"]),
        "kubeclaw-flow-reader"
    );
    let pod = &ds["spec"]["template"]["spec"];
    assert_eq!(pod["hostNetwork"], false);
    assert_eq!(pod["hostPID"], serde_yaml::Value::Null, "no hostPID");
    assert_eq!(str_at(pod, &["serviceAccountName"]), "kubeclaw-flow-reader");
    let c = &pod["containers"][0];
    let sc = &c["securityContext"];
    assert_eq!(sc["readOnlyRootFilesystem"], true);
    assert_eq!(sc["allowPrivilegeEscalation"], false);
    assert_eq!(sc["privileged"], serde_yaml::Value::Null);
    assert_eq!(sc["runAsUser"], 0);
    assert_eq!(
        sc["capabilities"]["drop"],
        serde_yaml::from_str::<Value>("[ALL]").unwrap()
    );
    assert_eq!(sc["capabilities"]["add"], serde_yaml::Value::Null);
    assert_eq!(str_at(sc, &["seccompProfile", "type"]), "RuntimeDefault");
    for r in ["requests", "limits"] {
        assert!(
            c["resources"][r]["cpu"].is_string() && c["resources"][r]["memory"].is_string(),
            "{r}"
        );
    }
    // Every node: an operator toleration, so the reader also runs on tainted (control-plane) nodes.
    assert!(pod["tolerations"]
        .as_sequence()
        .is_some_and(|t| t.iter().any(|t| t["operator"] == "Exists")));
    // Volumes: exactly ONE hostPath, the Hubble socket FILE (type Socket), read-only. The directory /var/run/cilium is never mounted:
    // it also holds cilium.sock, the agent API, and a read-only mount does not stop connect() on a Unix socket.
    let vols = pod["volumes"].as_sequence().expect("volumes");
    let host: Vec<_> = vols.iter().filter(|v| !v["hostPath"].is_null()).collect();
    assert_eq!(host.len(), 1);
    assert_eq!(
        str_at(host[0], &["hostPath", "path"]),
        "/var/run/cilium/hubble.sock"
    );
    assert_eq!(str_at(host[0], &["hostPath", "type"]), "Socket");
    assert!(
        !vols
            .iter()
            .any(|v| v["hostPath"]["path"] == "/var/run/cilium"
                || v["hostPath"]["type"] == "Directory"),
        "no hostPath of the cilium directory"
    );
    let mounts = c["volumeMounts"].as_sequence().expect("mounts");
    let m = mounts
        .iter()
        .find(|m| m["name"] == host[0]["name"])
        .expect("hubble mount");
    assert_eq!(m["readOnly"], true);
    assert_eq!(str_at(m, &["mountPath"]), "/run/hubble/hubble.sock");
    let tok = vols
        .iter()
        .find(|v| !v["projected"].is_null())
        .expect("projected token volume");
    let sat = &tok["projected"]["sources"][0]["serviceAccountToken"];
    assert_eq!(str_at(sat, &["audience"]), "kubeclaw");
    assert!(sat["expirationSeconds"].as_u64().is_some_and(|s| s >= 600));
    // Config: the namespace it watches, the coordinator route, the node, the token path and the socket.
    let env = |n: &str| {
        let e = c["env"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|e| e["name"] == n)
            .unwrap_or_else(|| panic!("no env {n}"));
        e.clone()
    };
    assert_eq!(str_at(&env("KUBECLAW_NAMESPACE"), &["value"]), "kubeclaw");
    assert_eq!(
        str_at(&env("KUBECLAW_EGRESS_REPORT_URL"), &["value"]),
        "http://coordinator.kubeclaw.svc:9003/v1/egress-events"
    );
    assert_eq!(
        str_at(&env("NODE_NAME"), &["valueFrom", "fieldRef", "fieldPath"]),
        "spec.nodeName"
    );
    assert_eq!(
        str_at(&env("HUBBLE_SOCKET"), &["value"]),
        "/run/hubble/hubble.sock"
    );
    let tp = str_at(&env("KUBECLAW_FLOW_READER_TOKEN_PATH"), &["value"]).to_string();
    let tm = mounts
        .iter()
        .find(|m| m["name"] == tok["name"])
        .expect("token mount");
    assert!(tp.starts_with(str_at(tm, &["mountPath"])), "{tp}");
    assert_eq!(tm["readOnly"], true);
    // Annotation-based attribution (R1): the reader needs no pod label, so nothing else is rendered for it.
}

#[test]
fn the_flow_reader_component_opens_coordinator_9003_to_its_namespace_and_names_its_account() {
    let docs = flow_reader_docs();
    let np = find(&docs, "NetworkPolicy", "coordinator-gateway-ingress");
    let rules = np["spec"]["ingress"].as_sequence().expect("ingress");
    let rule = rules
        .iter()
        .find(|r| {
            r["from"].as_sequence().is_some_and(|f| {
                f.iter().any(|p| {
                    p["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"]
                        == "kubeclaw-flow-reader"
                })
            })
        })
        .expect("a peer for the reader namespace");
    let from = rule["from"].as_sequence().unwrap();
    assert_eq!(
        from.len(),
        1,
        "ONE peer carrying both selectors (two peers would be an OR)"
    );
    assert_eq!(
        str_at(&from[0], &["podSelector", "matchLabels", "app"]),
        "kubeclaw-flow-reader"
    );
    assert_eq!(
        rule["ports"],
        serde_yaml::from_str::<Value>("[{protocol: TCP, port: 9003}]").unwrap()
    );
    // The base's rules are untouched.
    assert!(rules.len() >= 4);
    let coord = find(&docs, "Deployment", "coordinator");
    assert_eq!(
        container_env(coord, "KUBECLAW_FLOW_READER_SERVICE_ACCOUNT"),
        "kubeclaw-flow-reader/kubeclaw-flow-reader"
    );
    // Off by default.
    let base = yaml_docs(&try_render_layer("flow-reader-off", &flow_reader_layer(&[])).unwrap());
    assert!(base
        .iter()
        .all(|d| d["metadata"]["name"] != "kubeclaw-flow-reader"));
    let coord_off = find(&base, "Deployment", "coordinator");
    assert!(!serde_yaml::to_string(coord_off)
        .unwrap()
        .contains("FLOW_READER"));
}

#[test]
fn the_flow_reader_component_follows_the_install_namespace() {
    let dir = tenant_copy("flow-tenant", "tenant-a", "10.96.1.53", "10.96.1.54");
    let k =
        "resources:\n  - flow-tenant\ncomponents:\n  - ../../../deploy/components/hubble-egress\n";
    std::fs::write(
        repo_root()
            .join("e2e/target")
            .join(&dir.id)
            .join("kustomization.yaml"),
        k,
    )
    .unwrap();
    let docs = yaml_docs(&kustomize(&dir.root_rel()));
    assert_eq!(
        str_at(
            find(&docs, "Role", "kubeclaw-flow-reader"),
            &["metadata", "namespace"]
        ),
        "tenant-a"
    );
    assert_eq!(
        str_at(
            find(&docs, "RoleBinding", "kubeclaw-flow-reader"),
            &["metadata", "namespace"]
        ),
        "tenant-a"
    );
    let c = &find(&docs, "DaemonSet", "kubeclaw-flow-reader")["spec"]["template"]["spec"]
        ["containers"][0];
    let url = c["env"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "KUBECLAW_EGRESS_REPORT_URL")
        .unwrap();
    assert_eq!(
        str_at(url, &["value"]),
        "http://coordinator.tenant-a.svc:9003/v1/egress-events"
    );
}

#[test]
fn the_flow_reader_component_is_refused_with_single_namespace_in_either_order() {
    for (name, order) in [
        ("fr-sn-a", ["hubble-egress", "single-namespace"]),
        ("fr-sn-b", ["single-namespace", "hubble-egress"]),
    ] {
        let err = try_render_layer(name, &flow_reader_layer(&order)).expect_err("must not render");
        // hubble-egress last: its `test` on the rule single-namespace removed fails. single-namespace last: its Namespace-sourced
        // replacement meets two Namespaces. Either way the build fails.
        assert!(
            err.contains("capability-namespace") || err.contains("multiple matches"),
            "{order:?}: {err}"
        );
    }
}

#[test]
fn admin_bootstrap_refuses_a_render_with_the_flow_reader_namespace() {
    // Runs the real script with a stub `kubectl` on PATH: `create --dry-run` yields the List the real one would for a render holding
    // the reader's Namespace; `apply` and `label` would fail the test.
    use std::os::unix::fs::PermissionsExt;
    let dir = repo_root()
        .join("e2e/target")
        .join(unique_render_id("stub-kubectl"));
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    let stub = dir.join(["kube", "ctl"].concat());
    std::fs::write(
        &stub,
        "#!/bin/sh\ncase \"$1\" in\n  create) echo '{\"apiVersion\":\"v1\",\"kind\":\"List\",\"items\":[{\"apiVersion\":\"v1\",\"kind\":\"Namespace\",\"metadata\":{\"name\":\"kubeclaw-flow-reader\"}}]}';;\n  apply|label) echo \"UNEXPECTED $*\" >&2; exit 9;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = std::process::Command::new("bash")
        .arg(repo_root().join("deploy/reference/admin-bootstrap.sh"))
        .arg(repo_root().join("deploy/overlays/production"))
        .env("PATH", path)
        .output()
        .expect("run admin-bootstrap.sh");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must refuse: {err}");
    assert!(
        err.contains("hubble-egress") && err.contains("least-privilege"),
        "{err}"
    );
    assert!(!err.contains("UNEXPECTED"), "nothing was applied: {err}");
}

/// The `Deployment/coordinator` document of a render.
fn coordinator_deployment(rendered: &str) -> String {
    rendered
        .split("\n---\n")
        .find(|d| d.contains("kind: Deployment") && d.contains("name: coordinator\n"))
        .expect("a Deployment/coordinator document")
        .to_string()
}

#[test]
fn the_replicas_overlay_renders_two_active_replicas_and_the_default_overlay_is_unchanged() {
    let two = kustomize("e2e/manifests-replicas");
    let dep = coordinator_deployment(&two);
    assert!(dep.contains("replicas: 2"), "two replicas:\n{dep}");
    assert!(dep.contains("name: KUBECLAW_COORDINATOR_MODE"), "{dep}");
    assert!(
        !dep.contains("KUBECLAW_UNSTABLE_ALLOW_ACTIVE"),
        "the gate is gone:\n{dep}"
    );
    assert!(
        dep.contains("type: Recreate"),
        "strategy stays Recreate:\n{dep}"
    );
    assert_eq!(
        two.matches(
            "kind: Service\nmetadata:\n  labels:\n    app: coordinator\n  name: coordinator\n"
        )
        .count()
            + two
                .matches("kind: Service\nmetadata:\n  name: coordinator\n")
                .count(),
        1,
        "exactly one Service/coordinator"
    );
    let one = coordinator_deployment(&kustomize("e2e/manifests"));
    assert!(one.contains("replicas: 1"), "{one}");
    assert!(!one.contains("KUBECLAW_COORDINATOR_MODE"), "{one}");
    let prod = coordinator_deployment(&kustomize("deploy/overlays/production"));
    assert!(!prod.contains("KUBECLAW_COORDINATOR_MODE"), "{prod}");
    assert!(prod.contains("replicas: 1"), "{prod}");
}

// ---- HA R10, Task 7: the opt-in peer component (deploy/components/coordinator-peers) ----

/// `(port)` numbers of a rule's `ports` list.
fn rule_ports(rule: &Value) -> Vec<u64> {
    rule["ports"]
        .as_sequence()
        .expect("a ports list")
        .iter()
        .map(|p| {
            assert_eq!(p["protocol"], "TCP", "{p:?}");
            p["port"].as_u64().expect("a numeric port")
        })
        .collect()
}

/// Asserts `rule` is a peer rule: one `app: coordinator` pod selector under `peers_key`, ports 9002 and 9003 only.
fn assert_peer_rule(rule: &Value, peers_key: &str) {
    let peers = rule[peers_key].as_sequence().expect("a peer list");
    assert_eq!(peers.len(), 1, "{rule:?}");
    assert_eq!(
        peers[0]["podSelector"]["matchLabels"]["app"], "coordinator",
        "{rule:?}"
    );
    assert_eq!(peers[0].as_mapping().unwrap().len(), 1, "{rule:?}");
    assert_eq!(rule_ports(rule), [9002, 9003], "{rule:?}");
}

fn pod_ip_env(docs: &[Value]) -> Vec<Value> {
    find(docs, "Deployment", "coordinator")["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_sequence()
        .expect("an env list")
        .iter()
        .filter(|e| e["name"] == "KUBECLAW_POD_IP")
        .cloned()
        .collect()
}

#[test]
fn the_coordinator_peers_component_adds_one_ingress_and_one_egress_rule_on_9002_and_9003_and_the_pod_ip_env(
) {
    let base = yaml_docs(&kustomize("deploy/overlays/production"));
    let with = yaml_docs(&render_metrics_overlay("peers", &["coordinator-peers"]));
    let rules_of = |docs: &[Value], policy: &str, key: &str| {
        find(docs, "NetworkPolicy", policy)["spec"][key]
            .as_sequence()
            .expect("a rule list")
            .clone()
    };
    for (policy, key, peers_key) in [
        ("coordinator-gateway-ingress", "ingress", "from"),
        ("coordinator-egress", "egress", "to"),
    ] {
        let before = rules_of(&base, policy, key);
        let after = rules_of(&with, policy, key);
        assert_eq!(after.len(), before.len() + 1, "{policy}: one rule added");
        assert_eq!(
            after[..before.len()],
            before[..],
            "{policy}: existing rules untouched"
        );
        assert_peer_rule(after.last().unwrap(), peers_key);
    }
    assert!(pod_ip_env(&base).is_empty(), "the base has no pod IP env");
    let env = pod_ip_env(&with);
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(
        env[0]["valueFrom"]["fieldRef"]["fieldPath"], "status.podIP",
        "{env:?}"
    );
    assert!(env[0].get("value").is_none(), "{env:?}");
}

#[test]
fn the_base_and_production_overlays_render_without_the_peer_rules() {
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let docs = yaml_docs(&kustomize(path));
        for (policy, key) in [
            ("coordinator-gateway-ingress", "ingress"),
            ("coordinator-egress", "egress"),
        ] {
            let text =
                serde_yaml::to_string(&find(&docs, "NetworkPolicy", policy)["spec"][key]).unwrap();
            assert!(
                !text.contains("app: coordinator"),
                "{path}: {policy} has a peer rule:\n{text}"
            );
        }
        assert!(pod_ip_env(&docs).is_empty(), "{path}: no pod IP env");
    }
}

#[test]
fn the_e2e_replicas_overlay_includes_the_peer_rules_and_the_downward_api_env() {
    let docs = yaml_docs(&kustomize("e2e/manifests-replicas"));
    let ingress = find(&docs, "NetworkPolicy", "coordinator-gateway-ingress")["spec"]["ingress"]
        .as_sequence()
        .unwrap()
        .clone();
    assert_peer_rule(ingress.last().unwrap(), "from");
    let egress = find(&docs, "NetworkPolicy", "coordinator-egress")["spec"]["egress"]
        .as_sequence()
        .unwrap()
        .clone();
    assert_peer_rule(egress.last().unwrap(), "to");
    let env = pod_ip_env(&docs);
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(env[0]["valueFrom"]["fieldRef"]["fieldPath"], "status.podIP");
    // The existing replicas patches are kept.
    let dep = coordinator_deployment(&kustomize("e2e/manifests-replicas"));
    assert!(dep.contains("replicas: 2"), "{dep}");
    assert!(dep.contains("name: KUBECLAW_COORDINATOR_MODE"), "{dep}");
    // Drain 0 under the base grace of 30 s (harness-lib.sh's restore comment relies on the overlay setting it).
    let env = coordinator_env(&docs);
    assert!(
        env.contains(&(
            "KUBECLAW_COORDINATOR_DRAIN_SECONDS".to_string(),
            "0".to_string()
        )),
        "{env:?}"
    );
}

// ---- HA R11, Task 16: the coordinator-ha component (deploy/components/coordinator-ha) ----

/// The component laid over the production overlay, optionally with more components.
fn render_ha(name: &str, extra: &[&str]) -> String {
    let mut components = vec!["coordinator-ha"];
    components.extend_from_slice(extra);
    render_metrics_overlay(name, &components)
}

fn coordinator_env(docs: &[Value]) -> Vec<(String, String)> {
    find(docs, "Deployment", "coordinator")["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_sequence()
        .expect("an env list")
        .iter()
        .filter_map(|e| {
            Some((
                e["name"].as_str()?.to_string(),
                e["value"].as_str()?.to_string(),
            ))
        })
        .collect()
}

#[test]
fn the_coordinator_ha_component_renders_three_active_replicas_rolling_with_grace_165() {
    let docs = yaml_docs(&render_ha("ha", &[]));
    let dep = find(&docs, "Deployment", "coordinator");
    assert_eq!(dep["spec"]["replicas"], 3);
    let strategy = &dep["spec"]["strategy"];
    assert_eq!(strategy["type"], "RollingUpdate", "{strategy:?}");
    assert_eq!(strategy["rollingUpdate"]["maxSurge"], 1, "{strategy:?}");
    assert_eq!(
        strategy["rollingUpdate"]["maxUnavailable"], 0,
        "{strategy:?}"
    );
    assert_eq!(strategy.as_mapping().unwrap().len(), 2, "{strategy:?}");
    let pod = &dep["spec"]["template"]["spec"];
    assert_eq!(pod["terminationGracePeriodSeconds"], 165);
    let env = coordinator_env(&docs);
    let value = |n: &str| {
        let hits: Vec<_> = env.iter().filter(|(k, _)| k == n).collect();
        assert_eq!(hits.len(), 1, "{n} exactly once: {env:?}");
        hits[0].1.clone()
    };
    assert_eq!(value("KUBECLAW_COORDINATOR_MODE"), "active");
    let drain: u64 = value("KUBECLAW_COORDINATOR_DRAIN_SECONDS").parse().unwrap();
    assert_eq!(drain, 120);
    assert_eq!(
        pod["terminationGracePeriodSeconds"].as_u64().unwrap(),
        drain + 45,
        "grace = drain + 45"
    );
    let spread = pod["topologySpreadConstraints"]
        .as_sequence()
        .expect("a spread");
    assert_eq!(spread.len(), 1, "{spread:?}");
    assert_eq!(spread[0]["maxSkew"], 1);
    assert_eq!(spread[0]["topologyKey"], "kubernetes.io/hostname");
    assert_eq!(spread[0]["whenUnsatisfiable"], "ScheduleAnyway");
    assert_eq!(
        spread[0]["labelSelector"]["matchLabels"]["app"],
        "coordinator"
    );
    assert!(
        !render_ha("ha-gate", &[]).contains("KUBECLAW_UNSTABLE_ALLOW_ACTIVE"),
        "no hidden gate"
    );
}

#[test]
fn the_component_includes_the_peer_rules_and_the_pod_ip() {
    let docs = yaml_docs(&render_ha("ha-peers", &[]));
    let ingress = find(&docs, "NetworkPolicy", "coordinator-gateway-ingress")["spec"]["ingress"]
        .as_sequence()
        .unwrap()
        .clone();
    assert_peer_rule(ingress.last().unwrap(), "from");
    let egress = find(&docs, "NetworkPolicy", "coordinator-egress")["spec"]["egress"]
        .as_sequence()
        .unwrap()
        .clone();
    assert_peer_rule(egress.last().unwrap(), "to");
    let env = pod_ip_env(&docs);
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(env[0]["valueFrom"]["fieldRef"]["fieldPath"], "status.podIP");
}

#[test]
fn the_component_adds_a_pdb_with_max_unavailable_one() {
    // The component listed in the kustomization that sets `namespace:` (INSTALL): the PDB gets that namespace.
    let pdb_ns_id = unique_render_id("ha-pdb-ns");
    let dir = repo_root().join("e2e/target").join(&pdb_ns_id);
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).expect("fixture dir");
    std::fs::write(
        dir.join("kustomization.yaml"),
        "namespace: kubeclaw\nresources:\n  - ../../../deploy/overlays/production\ncomponents:\n  - ../../../deploy/components/coordinator-ha\n",
    )
    .expect("write fixture");
    let docs = yaml_docs(&kustomize(&format!("e2e/target/{pdb_ns_id}")));
    let pdb = find(&docs, "PodDisruptionBudget", "coordinator");
    assert_eq!(pdb["metadata"]["namespace"], "kubeclaw", "{pdb:?}");
    // Attached one level above the kustomization that sets the namespace, the PDB has none: hence the INSTALL rule.
    let docs = yaml_docs(&render_ha("ha-pdb", &[]));
    assert!(
        find(&docs, "PodDisruptionBudget", "coordinator")["metadata"]
            .get("namespace")
            .is_none(),
        "the rule INSTALL states is no longer needed: update it"
    );
    let pdbs: Vec<_> = docs
        .iter()
        .filter(|d| d["kind"] == "PodDisruptionBudget")
        .collect();
    assert_eq!(pdbs.len(), 1, "{pdbs:?}");
    assert_eq!(pdbs[0]["apiVersion"], "policy/v1");
    assert_eq!(pdbs[0]["metadata"]["name"], "coordinator");
    assert_eq!(pdbs[0]["spec"]["maxUnavailable"], 1);
    assert_eq!(
        pdbs[0]["spec"]["selector"]["matchLabels"]["app"],
        "coordinator"
    );
    assert_eq!(pdbs[0]["spec"].as_mapping().unwrap().len(), 2, "{pdbs:?}");
}

#[test]
fn the_component_renders_with_single_namespace() {
    let rendered = render_ha("ha-sn", &["single-namespace"]);
    assert!(
        !rendered.contains("\nkind: ClusterRole\n"),
        "single-namespace still applies"
    );
    let docs = yaml_docs(&rendered);
    find(&docs, "PodDisruptionBudget", "coordinator");
    assert_eq!(
        find(&docs, "Deployment", "coordinator")["spec"]["replicas"],
        3
    );
    assert_eq!(pod_ip_env(&docs).len(), 1);
}

#[test]
fn the_base_and_production_stay_one_replica_recreate_single_mode() {
    for path in ["deploy/base", "deploy/overlays/production", "e2e/manifests"] {
        let rendered = kustomize(path);
        let dep = coordinator_deployment(&rendered);
        assert!(dep.contains("\n  replicas: 1\n"), "{path}:\n{dep}");
        assert!(
            dep.contains("\n  strategy:\n    type: Recreate\n"),
            "{path}:\n{dep}"
        );
        for absent in [
            "KUBECLAW_COORDINATOR_MODE",
            "KUBECLAW_COORDINATOR_DRAIN_SECONDS",
            "topologySpreadConstraints",
            "terminationGracePeriodSeconds: 165",
            "rollingUpdate",
        ] {
            assert!(!dep.contains(absent), "{path}: {absent}:\n{dep}");
        }
        assert!(!rendered.contains("PodDisruptionBudget"), "{path}: no PDB");
    }
    assert_eq!(
        kustomize("deploy/base"),
        kustomize("deploy/base"),
        "render is deterministic"
    );
}

#[test]
fn the_deployer_role_can_create_and_patch_the_pdb() {
    let docs = yaml_docs(&kustomize("deploy/reference/deployer"));
    let role = find(&docs, "Role", "kubeclaw-deployer");
    let rule = role["rules"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|r| r["resources"][0] == "poddisruptionbudgets")
        .expect("a PDB rule");
    assert_eq!(rule["apiGroups"][0], "policy");
    assert_eq!(
        rule["resources"].as_sequence().unwrap().len(),
        1,
        "{rule:?}"
    );
    let verbs: Vec<&str> = rule["verbs"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(verbs, ["get", "create", "patch"]);
    assert!(
        rule.get("resourceNames").is_none(),
        "create cannot be limited by name"
    );
}

#[test]
fn e2e_manifests_ha_is_manifests_plus_the_component() {
    let k = std::fs::read_to_string(repo_root().join("e2e/manifests-ha/kustomization.yaml"))
        .expect("read");
    let v: Value = serde_yaml::from_str(&k).expect("yaml");
    assert_eq!(
        v["resources"].as_sequence().unwrap(),
        &[Value::from("../manifests")]
    );
    assert_eq!(
        v["components"].as_sequence().unwrap(),
        &[Value::from("../../deploy/components/coordinator-ha")]
    );
    // One patch of its own: the PDB's namespace (the namespace is set in e2e/manifests, below the component).
    let patches = v["patches"].as_sequence().expect("patches");
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert_eq!(patches[0]["target"]["kind"], "PodDisruptionBudget");
    let docs = yaml_docs(&kustomize("e2e/manifests-ha"));
    let dep = find(&docs, "Deployment", "coordinator");
    assert_eq!(dep["spec"]["replicas"], 3);
    assert_eq!(
        dep["spec"]["template"]["spec"]["terminationGracePeriodSeconds"],
        165
    );
    let pdb = find(&docs, "PodDisruptionBudget", "coordinator");
    assert_eq!(pdb["metadata"]["namespace"], "kubeclaw-e2e", "{pdb:?}");
    // Every namespaced object of the render has a namespace: none lands in the kubectl context's namespace.
    for d in &docs {
        if d["kind"] == "PodDisruptionBudget"
            || d["kind"] == "Deployment"
            || d["kind"] == "NetworkPolicy"
        {
            assert!(
                d["metadata"]["namespace"].is_string(),
                "{} {:?} has no namespace",
                d["kind"].as_str().unwrap_or(""),
                d["metadata"]["name"]
            );
        }
    }
}

// ---------------------------------------------------------------------------
// N4: the opt-in `envoy-egress` component (docs/specs/2026-12-19-v2-envoy-egress.md 5.8 to 5.12).
// ---------------------------------------------------------------------------

const ENVOY_PIN: &str = "envoyproxy/envoy:distroless-v1.40.2";

/// Renders a copy of `deploy/overlays/<overlay>` with the `envoy-egress` component added. The copy lives under
/// `<repo>/target/` (kustomize forbids absolute paths and parent escapes outside the root's own tree) and is removed
/// afterwards; its `../../` resource paths are repointed at `deploy/`. The component sits in the SAME kustomization as the
/// overlay's `images:`, exactly as an operator would write it.
fn envoy_overlay_render(overlay: &str) -> String {
    // The e2e overlay already layers the component itself and is rendered where it lives: its `../manifests` and
    // `../../deploy/...` paths are correct from there, so no scratch copy (and no rewrite) is needed.
    if overlay == "e2e-envoy" {
        return kustomize("e2e/manifests-envoy");
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let root = repo_root();
    let dir = root.join("target").join(format!(
        "envoy-render-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).expect("scratch overlay dir");
    for entry in std::fs::read_dir(root.join("deploy/overlays").join(overlay)).expect("overlay dir")
    {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == "kustomization.yaml" {
            continue;
        }
        std::fs::copy(entry.path(), dir.join(&name)).expect("copy overlay file");
    }
    let text = std::fs::read_to_string(
        root.join("deploy/overlays")
            .join(overlay)
            .join("kustomization.yaml"),
    )
    .expect("overlay kustomization");
    let mut text = text.replace("- ../../", "- ../../deploy/");
    text.push_str("components:\n  - ../../deploy/components/envoy-egress\n");
    std::fs::write(dir.join("kustomization.yaml"), text).expect("write scratch kustomization");
    let rel = format!("target/{}", dir.file_name().unwrap().to_string_lossy());
    let out = std::panic::catch_unwind(|| kustomize(&rel));
    let _ = std::fs::remove_dir_all(&dir);
    out.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

fn find_obj(docs: &[serde_yaml::Value], kind: &str, name: &str) -> serde_yaml::Value {
    docs.iter()
        .find(|d| d["kind"].as_str() == Some(kind) && d["metadata"]["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("{kind}/{name} not rendered"))
        .clone()
}

fn pod_spec(dep: &serde_yaml::Value) -> serde_yaml::Value {
    dep["spec"]["template"]["spec"].clone()
}

fn named<'a>(list: &'a serde_yaml::Value, name: &str) -> &'a serde_yaml::Value {
    list.as_sequence()
        .expect("a list")
        .iter()
        .find(|c| c["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no entry named {name}"))
}

fn port_pairs(c: &serde_yaml::Value) -> Vec<(String, u64)> {
    c["ports"]
        .as_sequence()
        .map(|p| {
            p.iter()
                .map(|x| {
                    (
                        x["name"].as_str().unwrap_or("").to_string(),
                        x["containerPort"].as_u64().unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v
}

fn broker_with_envoy() -> serde_yaml::Value {
    pod_spec(&find_obj(
        &yaml_docs(&envoy_overlay_render("production")),
        "Deployment",
        "broker",
    ))
}

fn probe(c: &serde_yaml::Value, which: &str) -> (String, u64) {
    let p = &c[which]["httpGet"];
    (
        p["path"].as_str().unwrap().to_string(),
        p["port"].as_u64().unwrap(),
    )
}

#[test]
fn envoy_component_port_plan_matches_spec_5_9() {
    let spec = broker_with_envoy();
    let broker = named(&spec["containers"], "broker");
    let envoy = named(&spec["containers"], "envoy");
    assert_eq!(
        sorted(port_pairs(broker)),
        sorted(vec![
            ("internal".to_string(), 8444),
            ("broker-health".to_string(), 9008)
        ])
    );
    assert_eq!(
        sorted(port_pairs(envoy)),
        sorted(vec![
            ("http".to_string(), 8443),
            ("envoy-stats".to_string(), 9006),
            ("envoy-health".to_string(), 9007)
        ])
    );
    assert!(
        port_pairs(broker).iter().all(|(_, p)| *p != 8443),
        "the broker must not declare 8443"
    );
}

#[test]
fn envoy_component_container_port_names_are_unique_across_containers_and_init_containers() {
    let spec = broker_with_envoy();
    let mut seen = Vec::new();
    for list in ["containers", "initContainers"] {
        for c in spec[list].as_sequence().expect("list") {
            for (n, _) in port_pairs(c) {
                assert!(!n.is_empty(), "every port in the envoy render is named");
                seen.push(n);
            }
        }
    }
    let n = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), n, "duplicate container port name in {seen:?}");
}

#[test]
fn envoy_component_probes() {
    let spec = broker_with_envoy();
    let broker = named(&spec["containers"], "broker");
    let envoy = named(&spec["containers"], "envoy");
    assert_eq!(probe(broker, "readinessProbe"), ("/healthz".into(), 9008));
    assert_eq!(probe(broker, "livenessProbe"), ("/healthz".into(), 9008));
    assert_eq!(probe(envoy, "readinessProbe"), ("/ready".into(), 9007));
    // I1: liveness is a TCP connect to 9007, not an httpGet: `stop_accepting_requests` sheds /live with a 503 too (measured in
    // envoy_acceptance.rs), which would make the kubelet restart Envoy under memory pressure.
    assert!(envoy["livenessProbe"]["httpGet"].is_null());
    assert_eq!(
        envoy["livenessProbe"]["tcpSocket"]["port"].as_u64(),
        Some(9007)
    );
}

fn mount<'a>(c: &'a serde_yaml::Value, name: &str) -> &'a serde_yaml::Value {
    named(&c["volumeMounts"], name)
}

#[test]
fn envoy_component_security_and_resources() {
    let spec = broker_with_envoy();
    let envoy = named(&spec["containers"], "envoy");
    let init = named(&spec["initContainers"], "envoy-roots");
    for c in [envoy, init] {
        let sc = &c["securityContext"];
        assert_eq!(sc["runAsUser"].as_u64(), Some(65532));
        assert_eq!(sc["runAsGroup"].as_u64(), Some(65532));
        assert_eq!(sc["runAsNonRoot"].as_bool(), Some(true));
        assert_eq!(sc["readOnlyRootFilesystem"].as_bool(), Some(true));
        assert_eq!(sc["allowPrivilegeEscalation"].as_bool(), Some(false));
        assert_eq!(sc["capabilities"]["drop"][0].as_str(), Some("ALL"));
        assert_eq!(sc["capabilities"]["drop"].as_sequence().unwrap().len(), 1);
    }
    assert_eq!(
        envoy["resources"]["requests"]["memory"].as_str(),
        Some("1536Mi")
    );
    assert_eq!(
        envoy["resources"]["limits"]["memory"].as_str(),
        Some("1536Mi")
    );
    let args: Vec<&str> = envoy["args"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        ["-c", "/etc/envoy/envoy.yaml", "--disable-hot-restart"]
    );
    assert_eq!(envoy["image"].as_str(), Some(ENVOY_PIN));
    assert_eq!(
        mount(envoy, "envoy-roots")["mountPath"].as_str(),
        Some("/roots")
    );
    assert_eq!(
        mount(envoy, "envoy-roots")["readOnly"].as_bool(),
        Some(true)
    );
    assert_ne!(
        mount(init, "envoy-roots")["readOnly"].as_bool(),
        Some(true),
        "envoy-roots writes /roots"
    );
    assert_eq!(
        mount(init, "envoy-roots")["mountPath"].as_str(),
        Some("/roots")
    );
    assert_eq!(
        mount(envoy, "envoy-sock")["mountPath"].as_str(),
        Some("/sock")
    );
    assert_ne!(
        mount(envoy, "envoy-sock")["readOnly"].as_bool(),
        Some(true),
        "/sock is writable"
    );
    assert_eq!(
        mount(envoy, "envoy-config")["mountPath"].as_str(),
        Some("/etc/envoy")
    );
    for v in ["envoy-roots", "envoy-sock"] {
        assert!(
            named(&spec["volumes"], v)["emptyDir"].is_mapping(),
            "{v} is an emptyDir"
        );
    }
    assert_eq!(
        named(&spec["volumes"], "envoy-config")["configMap"]["name"].as_str(),
        Some("envoy-config")
    );
}

#[test]
fn envoy_component_broker_env() {
    let spec = broker_with_envoy();
    let broker = named(&spec["containers"], "broker");
    let env = |n: &str| {
        named(&broker["env"], n)["value"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(env("KUBECLAW_BROKER_DATA_PLANE"), "envoy");
    assert_eq!(env("KUBECLAW_BROKER_AUTHZ_BIND"), "127.0.0.1:18081");
    assert_eq!(env("KUBECLAW_BROKER_ROUTER_BIND"), "127.0.0.1:18443");
    assert_eq!(env("KUBECLAW_BROKER_HEALTH_BIND"), "0.0.0.0:9008");
    let init = named(&spec["initContainers"], "envoy-roots");
    let args: Vec<&str> = init["args"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(args, ["write-roots", "/roots/ca.pem"]);
    assert_eq!(
        init["image"], broker["image"],
        "an overlay `images:` entry must retarget both"
    );
}

#[test]
fn envoy_component_service_and_default_container() {
    let with = yaml_docs(&envoy_overlay_render("production"));
    let without = yaml_docs(&kustomize("deploy/overlays/production"));
    assert_eq!(
        find_obj(&with, "Service", "broker"),
        find_obj(&without, "Service", "broker")
    );
    let dep = find_obj(&with, "Deployment", "broker");
    assert_eq!(
        dep["spec"]["template"]["metadata"]["annotations"]
            ["kubectl.kubernetes.io/default-container"]
            .as_str(),
        Some("broker")
    );
    let spec = pod_spec(&dep);
    let names: Vec<&str> = spec["containers"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["broker", "envoy"]);
}

#[test]
fn envoy_stats_ingress_policy_uses_the_metrics_peer_selector() {
    let docs = yaml_docs(&envoy_overlay_render("production"));
    let np = find_obj(&docs, "NetworkPolicy", "envoy-stats-ingress");
    assert_eq!(
        np["spec"]["podSelector"]["matchLabels"]["app"].as_str(),
        Some("broker")
    );
    let rules = np["spec"]["ingress"].as_sequence().unwrap();
    assert_eq!(rules.len(), 1);
    let metrics_text = read_doc("deploy/components/metrics/networkpolicy.yaml");
    let metrics = yaml_docs(&metrics_text);
    let broker_metrics = find_obj(&metrics, "NetworkPolicy", "broker-metrics-ingress");
    assert_eq!(
        rules[0]["from"],
        broker_metrics["spec"]["ingress"][0]["from"]
    );
    let ports = rules[0]["ports"].as_sequence().unwrap();
    assert_eq!(ports.len(), 1);
    assert_eq!(ports[0]["protocol"].as_str(), Some("TCP"));
    assert_eq!(ports[0]["port"].as_u64(), Some(9006));
}

/// The broker container's resources, as rendered: requests 256Mi memory and 100m cpu, a 1Gi memory limit and no cpu limit.
/// That is the Burstable QoS class (requests are set and the limits differ from them), and the Envoy-mode broker container
/// inherits the same figures while the Envoy container keeps its own.
#[test]
fn the_broker_container_carries_memory_requests_and_a_memory_limit_in_both_modes() {
    fn check(spec: &serde_yaml::Value, what: &str) {
        let r = &named(&spec["containers"], "broker")["resources"];
        let want: serde_yaml::Value =
            serde_yaml::from_str("requests: {memory: 256Mi, cpu: 100m}\nlimits: {memory: 1Gi}\n")
                .unwrap();
        assert_eq!(r, &want, "{what}: broker resources");
        assert!(r["limits"].get("cpu").is_none(), "{what}: no cpu limit");
        assert_ne!(
            r["requests"]["memory"], r["limits"]["memory"],
            "{what}: Burstable"
        );
    }
    for path in ["deploy/overlays/production", "e2e/manifests"] {
        let docs = yaml_docs(&kustomize(path));
        check(&pod_spec(&find_obj(&docs, "Deployment", "broker")), path);
    }
    let docs = yaml_docs(&envoy_overlay_render("production"));
    let spec = pod_spec(&find_obj(&docs, "Deployment", "broker"));
    check(&spec, "production + envoy-egress");
    let envoy = named(&spec["containers"], "envoy");
    assert_eq!(
        envoy["resources"]["requests"]["memory"].as_str(),
        Some("1536Mi")
    );
    assert_eq!(
        envoy["resources"]["limits"]["memory"].as_str(),
        Some("1536Mi")
    );
}

#[test]
fn envoy_component_config_copy_equals_the_production_file() {
    let root = repo_root();
    let prod =
        std::fs::read(root.join("crates/broker/envoy/envoy.yaml")).expect("production envoy.yaml");
    let copy = std::fs::read(root.join("deploy/components/envoy-egress/envoy.yaml"))
        .expect("component envoy.yaml");
    assert!(
        prod == copy,
        "deploy/components/envoy-egress/envoy.yaml drifted from crates/broker/envoy/envoy.yaml"
    );
    let docs = yaml_docs(&envoy_overlay_render("production"));
    let cm = find_obj(&docs, "ConfigMap", "envoy-config");
    assert_eq!(
        cm["data"]["envoy.yaml"].as_str().unwrap().as_bytes(),
        prod.as_slice()
    );
    // Tags are trailing comments only, so the file is valid Envoy config as it stands (the N3 lint test runs it through
    // `envoy --mode validate`); here: it parses as YAML and carries no tag outside a comment.
    let parsed: serde_yaml::Value = serde_yaml::from_slice(&prod).expect("envoy.yaml is YAML");
    assert!(parsed["static_resources"].is_mapping());
    for line in String::from_utf8(prod)
        .unwrap()
        .lines()
        .filter(|l| l.contains("@n:") || l.contains("@path:"))
    {
        let code = line.split(" # ").next().unwrap();
        assert!(!code.contains('@'), "tag outside a comment: {line}");
    }
}

#[test]
fn envoy_image_pin_is_one_value_everywhere() {
    let root = repo_root();
    let testkit = std::fs::read_to_string(root.join("crates/broker/src/envoy/testkit.rs")).unwrap();
    let ci = std::fs::read_to_string(root.join("scripts/ci.sh")).unwrap();
    assert!(
        testkit.contains(&format!("const DEFAULT_IMAGE: &str = \"{ENVOY_PIN}\"")),
        "testkit pin drifted"
    );
    assert!(
        ci.contains(&format!(
            "ENVOY_IMAGE=\"${{KUBECLAW_ENVOY_IMAGE:-{ENVOY_PIN}}}\""
        )),
        "ci.sh pin drifted"
    );
    let spec = broker_with_envoy();
    assert_eq!(
        named(&spec["containers"], "envoy")["image"].as_str(),
        Some(ENVOY_PIN)
    );
    let (name, tag) = ENVOY_PIN.split_once(':').unwrap();
    let kust =
        std::fs::read_to_string(root.join("deploy/components/envoy-egress/kustomization.yaml"))
            .unwrap();
    assert!(kust.contains(&format!("newName: {name}")) && kust.contains(&format!("newTag: {tag}")));
    // The chart's default Envoy image (broker.envoy.image) is the same pin.
    let values: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(root.join("charts/kubeclaw/values.yaml")).unwrap(),
    )
    .expect("chart values.yaml");
    let image = &values["broker"]["envoy"]["image"];
    assert_eq!(image["repository"].as_str(), Some(name), "chart repository");
    assert_eq!(image["tag"].as_str(), Some(tag), "chart tag");
}

#[test]
fn envoy_chart_config_copy_equals_the_production_file() {
    let root = repo_root();
    let prod = std::fs::read(root.join("crates/broker/envoy/envoy.yaml")).unwrap();
    let chart = std::fs::read(root.join("charts/kubeclaw/files/envoy.yaml"))
        .expect("charts/kubeclaw/files/envoy.yaml");
    assert!(
        prod == chart,
        "charts/kubeclaw/files/envoy.yaml drifted from crates/broker/envoy/envoy.yaml"
    );
}

#[test]
fn rust_render_is_unchanged_without_the_component() {
    let plain = kustomize("deploy/overlays/production");
    assert!(
        !plain.contains("name: envoy"),
        "no envoy container or object without the component"
    );
    assert!(!plain.contains("envoy-config") && !plain.contains("envoy-stats-ingress"));
    let dep = find_obj(&yaml_docs(&plain), "Deployment", "broker");
    assert!(pod_spec(&dep)["initContainers"].is_null());
    assert_eq!(pod_spec(&dep)["containers"].as_sequence().unwrap().len(), 1);
    let with = envoy_overlay_render("production");
    assert!(
        with.contains("name: envoy-config") && with.contains("name: envoy-stats-ingress"),
        "positive control"
    );
}

/// Renders a scratch kustomization under `<repo>/target/` (INSTALL section 2's layered operator overlay), then removes it.
fn render_scratch_kustomization(text: &str) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "envoy-layered-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    let dir = repo_root().join("target").join(&name);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    std::fs::write(dir.join("kustomization.yaml"), text).expect("write scratch kustomization");
    let out = std::panic::catch_unwind(|| kustomize(&format!("target/{name}")));
    let _ = std::fs::remove_dir_all(&dir);
    out.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
fn envoy_roots_follows_the_broker_image_in_a_layered_operator_overlay_with_its_own_images_block() {
    // Both spellings an operator might put in `images:`: the production overlay's already-retargeted name, and the base name.
    for name in ["REGISTRY/kubeclaw-broker", "kubeclaw-broker"] {
        let text = format!(
            "namespace: kubeclaw\nresources: [../../deploy/overlays/production]\ncomponents: [../../deploy/components/envoy-egress]\nimages:\n  - {{name: {name}, newName: reg.example/b, newTag: v9}}\n"
        );
        let spec = pod_spec(&find_obj(
            &yaml_docs(&render_scratch_kustomization(&text)),
            "Deployment",
            "broker",
        ));
        let broker = named(&spec["containers"], "broker")["image"].clone();
        let init = named(&spec["initContainers"], "envoy-roots")["image"].clone();
        assert_eq!(broker, init, "images diverge for images: name {name}");
    }
    // The retarget is real (not vacuously equal) for the spelling that matches.
    let text = "namespace: kubeclaw\nresources: [../../deploy/overlays/production]\ncomponents: [../../deploy/components/envoy-egress]\nimages:\n  - {name: REGISTRY/kubeclaw-broker, newName: reg.example/b, newTag: v9}\n";
    let spec = pod_spec(&find_obj(
        &yaml_docs(&render_scratch_kustomization(text)),
        "Deployment",
        "broker",
    ));
    assert_eq!(
        named(&spec["initContainers"], "envoy-roots")["image"].as_str(),
        Some("reg.example/b:v9")
    );
}

/// The shape INSTALL "Enabling it" documents: a layer above production that sets `namespace:` itself. Without that line the
/// component's ConfigMap and NetworkPolicy would render with no namespace (production's transformer only covers its own
/// resources) and `kubectl apply -k` would put them in the context namespace.
#[test]
fn envoy_component_layered_above_production_carries_the_namespace_the_layer_sets() {
    let doc = std::fs::read_to_string(repo_root().join("docs/INSTALL.md")).expect("INSTALL");
    let at = doc.find("### Enabling it").expect("Enabling it section");
    let section = &doc[at..at + doc[at..].find("### Ports and the stats policy").unwrap()];
    assert!(
        section.contains("namespace: kubeclaw") && section.contains("sets `namespace:`"),
        "INSTALL's envoy example must set namespace in the layer that lists the component"
    );
    let text = "namespace: kubeclaw\nresources: [../../deploy/overlays/production]\ncomponents: [../../deploy/components/envoy-egress]\n";
    let docs = yaml_docs(&render_scratch_kustomization(text));
    for (kind, name) in [
        ("ConfigMap", "envoy-config"),
        ("NetworkPolicy", "envoy-stats-ingress"),
        ("Deployment", "broker"),
    ] {
        assert_eq!(
            find_obj(&docs, kind, name)["metadata"]["namespace"].as_str(),
            Some("kubeclaw"),
            "{kind}/{name}"
        );
    }
    // Negative control: the layer without `namespace:` leaves the component's objects unnamespaced.
    let bare = "resources: [../../deploy/overlays/production]\ncomponents: [../../deploy/components/envoy-egress]\n";
    let docs = yaml_docs(&render_scratch_kustomization(bare));
    assert!(find_obj(&docs, "ConfigMap", "envoy-config")["metadata"]["namespace"].is_null());
}

#[test]
fn envoy_roots_follows_the_broker_image_when_the_component_shares_the_images_kustomization() {
    let root = repo_root();
    let prod = std::fs::read_to_string(root.join("deploy/overlays/production/kustomization.yaml"))
        .unwrap();
    let rendered = envoy_overlay_render("production");
    let spec = pod_spec(&find_obj(&yaml_docs(&rendered), "Deployment", "broker"));
    assert_eq!(
        named(&spec["containers"], "broker")["image"],
        named(&spec["initContainers"], "envoy-roots")["image"]
    );
    assert!(
        prod.contains("name: kubeclaw-broker"),
        "production images: block is the one under test"
    );
}

// ---------------------------------------------------------------------------
// N4 task 4: the e2e overlay `e2e/manifests-envoy` (selected by KUBECLAW_E2E_DATA_PLANE=envoy).
// ---------------------------------------------------------------------------

fn e2e_envoy_docs() -> Vec<serde_yaml::Value> {
    yaml_docs(&envoy_overlay_render("e2e-envoy"))
}

fn e2e_envoy_broker() -> serde_yaml::Value {
    pod_spec(&find_obj(&e2e_envoy_docs(), "Deployment", "broker"))
}

fn object_keys(docs: &[serde_yaml::Value]) -> std::collections::BTreeSet<String> {
    docs.iter()
        .map(|d| {
            format!(
                "{}/{}",
                d["kind"].as_str().unwrap_or(""),
                d["metadata"]["name"].as_str().unwrap_or("")
            )
        })
        .collect()
}

#[test]
fn envoy_overlay_keeps_the_broker_container_first() {
    let spec = e2e_envoy_broker();
    let names: Vec<&str> = spec["containers"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["broker", "envoy"]);
}

#[test]
fn envoy_overlay_renders_one_broker_pod_with_the_port_plan() {
    let docs = e2e_envoy_docs();
    for d in &docs {
        let kind = d["kind"].as_str().unwrap_or("");
        if ["Namespace", "ClusterRole", "ClusterRoleBinding"].contains(&kind) {
            continue;
        }
        assert_eq!(
            d["metadata"]["namespace"].as_str(),
            Some("kubeclaw-e2e"),
            "{kind}/{} is namespaced into the e2e namespace",
            d["metadata"]["name"].as_str().unwrap_or("")
        );
    }
    for (kind, name) in [
        ("ConfigMap", "envoy-config"),
        ("NetworkPolicy", "envoy-stats-ingress"),
    ] {
        find_obj(&docs, kind, name);
    }
    assert_eq!(
        docs.iter()
            .filter(|d| d["kind"].as_str() == Some("Deployment")
                && d["metadata"]["name"].as_str() == Some("broker"))
            .count(),
        1
    );
    let spec = e2e_envoy_broker();
    let broker = named(&spec["containers"], "broker");
    let envoy = named(&spec["containers"], "envoy");
    assert_eq!(
        sorted(port_pairs(broker)),
        sorted(vec![
            ("internal".to_string(), 8444),
            ("metrics".to_string(), 9005),
            ("broker-health".to_string(), 9008)
        ])
    );
    assert_eq!(
        sorted(port_pairs(envoy)),
        sorted(vec![
            ("http".to_string(), 8443),
            ("envoy-stats".to_string(), 9006),
            ("envoy-health".to_string(), 9007)
        ])
    );
    let mut names = Vec::new();
    for c in spec["containers"].as_sequence().unwrap() {
        names.extend(port_pairs(c).into_iter().map(|(n, _)| n));
    }
    assert_eq!(
        names.len(),
        sorted(names.clone())
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    );
    assert_eq!(probe(broker, "readinessProbe"), ("/healthz".into(), 9008));
    assert_eq!(probe(envoy, "readinessProbe"), ("/ready".into(), 9007));
}

#[test]
fn envoy_overlay_keeps_never_pull_policy_on_every_image_it_adds() {
    let spec = e2e_envoy_broker();
    for (list, name) in [("containers", "envoy"), ("initContainers", "envoy-roots")] {
        assert_eq!(
            named(&spec[list], name)["imagePullPolicy"].as_str(),
            Some("Never"),
            "{name}"
        );
    }
    assert_eq!(
        named(&spec["containers"], "envoy")["image"].as_str(),
        Some(ENVOY_PIN)
    );
    assert_eq!(
        named(&spec["initContainers"], "envoy-roots")["image"],
        named(&spec["containers"], "broker")["image"]
    );
}

fn env_value<'a>(c: &'a serde_yaml::Value, name: &str) -> Option<&'a serde_yaml::Value> {
    c["env"]
        .as_sequence()?
        .iter()
        .find(|e| e["name"].as_str() == Some(name))
}

#[test]
fn envoy_overlay_mirrors_the_dynamic_ca_bundle_onto_the_roots_init_container() {
    let spec = e2e_envoy_broker();
    let broker = named(&spec["containers"], "broker");
    let init = named(&spec["initContainers"], "envoy-roots");
    let want =
        env_value(broker, "KUBECLAW_DYNAMIC_CA_BUNDLE").expect("the e2e broker sets the bundle");
    assert_eq!(
        want["value"].as_str(),
        Some("/etc/kubeclaw-dynamic-ca/ca.pem")
    );
    assert_eq!(env_value(init, "KUBECLAW_DYNAMIC_CA_BUNDLE"), Some(want));
    let mount_want = mount(broker, "dynamic-ca");
    assert_eq!(mount_want["readOnly"].as_bool(), Some(true));
    assert_eq!(mount(init, "dynamic-ca"), mount_want);
    named(&spec["volumes"], "dynamic-ca");
}

#[test]
fn envoy_overlay_differs_from_the_rust_overlay_only_in_the_broker_pod_and_the_two_new_objects() {
    let rust = yaml_docs(&kustomize("e2e/manifests"));
    let envoy = e2e_envoy_docs();
    let mut want = object_keys(&rust);
    want.insert("ConfigMap/envoy-config".into());
    want.insert("NetworkPolicy/envoy-stats-ingress".into());
    assert_eq!(object_keys(&envoy), want);
    for d in &rust {
        let kind = d["kind"].as_str().unwrap_or("");
        let name = d["metadata"]["name"].as_str().unwrap_or("");
        if (kind, name) == ("Deployment", "broker") {
            continue;
        }
        assert_eq!(
            &find_obj(&envoy, kind, name),
            d,
            "{kind}/{name} must be equal in both overlays"
        );
    }
}

// N4 task 4 fix: the component's bare `$patch: delete` of the broker's `http` 8443 port works whatever else touches the port list.
fn assert_broker_has_no_8443_and_unique_port_names(label: &str, spec: &serde_yaml::Value) {
    let broker = named(&spec["containers"], "broker");
    assert!(
        port_pairs(broker).iter().all(|(_, p)| *p != 8443),
        "{label}: the broker must not declare 8443: {:?}",
        port_pairs(broker)
    );
    let mut names = Vec::new();
    for list in ["containers", "initContainers"] {
        for c in spec[list].as_sequence().expect("list") {
            names.extend(port_pairs(c).into_iter().map(|(n, _)| n));
        }
    }
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "{label}: duplicate container port names {names:?}"
    );
}

#[test]
fn envoy_component_deletes_the_broker_port_in_every_component_order_with_metrics() {
    let prod = "resources: [../../deploy/overlays/production]\ncomponents:\n";
    let envoy = "  - ../../deploy/components/envoy-egress\n";
    let metrics = "  - ../../deploy/components/metrics\n";
    for (label, comps) in [
        ("envoy", envoy.to_string()),
        ("metrics then envoy", format!("{metrics}{envoy}")),
        ("envoy then metrics", format!("{envoy}{metrics}")),
    ] {
        let docs = yaml_docs(&render_scratch_kustomization(&format!("{prod}{comps}")));
        let spec = pod_spec(&find_obj(&docs, "Deployment", "broker"));
        assert_broker_has_no_8443_and_unique_port_names(label, &spec);
        if comps.contains("metrics") {
            assert!(
                port_pairs(named(&spec["containers"], "broker"))
                    .contains(&("metrics".to_string(), 9005)),
                "{label}"
            );
        }
    }
    assert_broker_has_no_8443_and_unique_port_names("e2e overlay", &e2e_envoy_broker());
}

#[test]
fn envoy_component_keeps_the_broker_container_first_in_every_component_order() {
    // The chart pins the same order in scripts/tests/chart_test.sh ("envoy render ... == [broker, envoy]").
    let prod = "resources: [../../deploy/overlays/production]\ncomponents:\n";
    let envoy = "  - ../../deploy/components/envoy-egress\n";
    let metrics = "  - ../../deploy/components/metrics\n";
    for (label, comps) in [
        ("envoy", envoy.to_string()),
        ("metrics then envoy", format!("{metrics}{envoy}")),
        ("envoy then metrics", format!("{envoy}{metrics}")),
    ] {
        let docs = yaml_docs(&render_scratch_kustomization(&format!("{prod}{comps}")));
        let spec = pod_spec(&find_obj(&docs, "Deployment", "broker"));
        let names: Vec<&str> = spec["containers"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["broker", "envoy"], "{label}");
    }
}

#[test]
fn metrics_component_broker_port_carries_no_explicit_protocol_and_nothing_else_changed() {
    let docs = yaml_docs(&render_scratch_kustomization(
        "resources: [../../deploy/overlays/production]\ncomponents:\n  - ../../deploy/components/metrics\n",
    ));
    let spec = pod_spec(&find_obj(&docs, "Deployment", "broker"));
    let broker = named(&spec["containers"], "broker");
    let port: Vec<_> = broker["ports"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter(|p| p["name"].as_str() == Some("metrics"))
        .collect();
    assert_eq!(port.len(), 1);
    assert!(
        port[0].get("protocol").is_none(),
        "TCP is the default; the explicit field is what broke the delete"
    );
    assert_eq!(port[0]["containerPort"].as_u64(), Some(9005));
    assert_eq!(
        env_value(broker, "KUBECLAW_BROKER_METRICS_BIND").unwrap()["value"].as_str(),
        Some("0.0.0.0:9005")
    );
}

// ---- broker job-token pod binding: the two environment variables ----

fn helm_bin() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("helm"))
            .find(|c| c.is_file())
    }) {
        return p;
    }
    let home = std::env::var_os("HOME").expect("HOME is set");
    let p = std::path::Path::new(&home).join(".local/bin/helm");
    assert!(
        p.is_file(),
        "helm is not on PATH or in ~/.local/bin (scripts/install-helm.sh ~/.local/bin)"
    );
    p
}

/// `helm template` of the chart with `args`; `show_only` limits the output to one template.
fn helm_render(args: &[&str], show_only: Option<&str>) -> String {
    let mut cmd = std::process::Command::new(helm_bin());
    cmd.args(["template", "kubeclaw", "charts/kubeclaw", "-n", "kubeclaw"]);
    if let Some(t) = show_only {
        cmd.args(["--show-only", t]);
    }
    let out = cmd
        .args(args)
        .current_dir(repo_root())
        .output()
        .expect("spawn helm");
    assert!(
        out.status.success(),
        "helm template {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("helm output is UTF-8")
}

fn broker_container(rendered: &str) -> serde_yaml::Value {
    let docs = yaml_docs(rendered);
    let spec = pod_spec(&find_obj(&docs, "Deployment", "broker"));
    named(&spec["containers"], "broker").clone()
}

fn env_str(c: &serde_yaml::Value, name: &str) -> Option<String> {
    env_value(c, name).map(|e| e["value"].as_str().expect("a string value").to_string())
}

#[test]
fn broker_env_carries_pod_binding_and_the_grace_default() {
    const BINDING: &str = "KUBECLAW_BROKER_POD_BINDING";
    const GRACE: &str = "KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS";
    // The kustomize base documents both variables in comments only and renders no entry: the broker's own defaults
    // (audit, 60 seconds) apply. The built-in defaults are pinned in the broker source, which the base comment cites.
    let kz = broker_container(&kustomize("deploy/overlays/production"));
    assert!(env_value(&kz, BINDING).is_none(), "the base sets no entry");
    assert!(env_value(&kz, GRACE).is_none(), "the base sets no entry");
    let base = std::fs::read_to_string(repo_root().join("deploy/base/broker.yaml")).unwrap();
    assert!(
        base.contains(BINDING) && base.contains(GRACE),
        "the base comments name both"
    );
    let bin = std::fs::read_to_string(repo_root().join("crates/broker/src/bin/kubeclaw-broker.rs"))
        .unwrap();
    assert!(bin.contains(BINDING) && bin.contains(GRACE));
    // The chart renders both explicitly, with the same defaults.
    let chart = broker_container(&helm_render(&[], None));
    assert_eq!(env_str(&chart, BINDING).as_deref(), Some("audit"));
    assert_eq!(env_str(&chart, GRACE).as_deref(), Some("60"));
    let set = broker_container(&helm_render(
        &[
            "--set",
            "broker.podBinding=enforce",
            "--set",
            "broker.jobRegistryGraceSeconds=900",
        ],
        None,
    ));
    assert_eq!(env_str(&set, BINDING).as_deref(), Some("enforce"));
    assert_eq!(env_str(&set, GRACE).as_deref(), Some("900"));
}

#[test]
fn chart_refuses_an_unknown_binding_mode_and_an_out_of_range_grace() {
    for args in [
        &["--set", "broker.podBinding=strict"][..],
        &["--set", "broker.podBinding="][..],
        &["--set", "broker.jobRegistryGraceSeconds=901"][..],
        &["--set", "broker.jobRegistryGraceSeconds=-1"][..],
        &["--set", "broker.jobRegistryGraceSeconds=null"][..],
        &["--set", "broker.jobRegistryGraceSeconds=true"][..],
        &["--set", "broker.podBinding=null"][..],
        &["--set", "broker.podBinding=true"][..],
    ] {
        let out = std::process::Command::new(helm_bin())
            .args(["template", "kubeclaw", "charts/kubeclaw", "-n", "kubeclaw"])
            .args(args)
            .current_dir(repo_root())
            .output()
            .expect("spawn helm");
        assert!(!out.status.success(), "{args:?} must fail the render");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("broker.podBinding") || err.contains("broker.jobRegistryGraceSeconds"),
            "{err}"
        );
    }
    for ok in ["0", "900"] {
        helm_render(
            &["--set", &format!("broker.jobRegistryGraceSeconds={ok}")],
            None,
        );
    }
}

/// The NOTES.txt text as the chart renders it. `helm template` never prints NOTES.txt, so the chart is copied to a scratch
/// directory and the REAL NOTES.txt is embedded, byte for byte, as a named template that an extra ConfigMap template emits.
fn rendered_notes(args: &[&str]) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &target);
            } else {
                std::fs::copy(e.path(), &target).unwrap();
            }
        }
    }
    let dir = repo_root().join("target").join(format!(
        "notes-probe-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    copy_dir(&repo_root().join("charts/kubeclaw"), &dir.join("kubeclaw"));
    let notes =
        std::fs::read_to_string(repo_root().join("charts/kubeclaw/templates/NOTES.txt")).unwrap();
    std::fs::write(
        dir.join("kubeclaw/templates/notes-probe.yaml"),
        format!(
            "{{{{- define \"probe.notes\" -}}}}\n{notes}{{{{- end -}}}}\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: notes-probe\ndata:\n  text: {{{{ include \"probe.notes\" . | toJson }}}}\n"
        ),
    )
    .unwrap();
    let out = std::process::Command::new(helm_bin())
        .args(["template", "kubeclaw"])
        .arg(dir.join("kubeclaw"))
        .args([
            "-n",
            "kubeclaw",
            "--show-only",
            "templates/notes-probe.yaml",
        ])
        .args(args)
        .output()
        .expect("spawn helm");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let docs = yaml_docs(&String::from_utf8(out.stdout).unwrap());
    docs[0]["data"]["text"].as_str().expect("text").to_string()
}

#[test]
fn notes_warn_only_when_task_policies_are_on_and_binding_is_not_enforce() {
    let on = [
        "--set",
        "coordinator.extraEnv[0].name=KUBECLAW_TASK_NETWORK_POLICIES",
        "--set-string",
        "coordinator.extraEnv[0].value=true",
    ];
    let warn = |mode: &str| {
        format!(
            "Task network policies are on but broker.podBinding is \"{mode}\": scoped tasks are always bound to their pod, \
             other job tokens only when it is \"enforce\". Read kubeclaw_broker_pod_binding_total before switching."
        )
    };
    // policies on, binding audit (the default) or off: the warning, naming the mode
    assert!(rendered_notes(&on).contains(&warn("audit")));
    let mut off_args = on.to_vec();
    off_args.extend(["--set", "broker.podBinding=off"]);
    assert!(rendered_notes(&off_args).contains(&warn("off")));
    // policies on, enforce: silent
    let mut enforce_args = on.to_vec();
    enforce_args.extend(["--set", "broker.podBinding=enforce"]);
    assert!(!rendered_notes(&enforce_args).contains("Task network policies are on"));
    // policies off (unset, or false), any mode: silent
    assert!(!rendered_notes(&[]).contains("Task network policies are on"));
    let false_args = [
        "--set",
        "coordinator.extraEnv[0].name=KUBECLAW_TASK_NETWORK_POLICIES",
        "--set-string",
        "coordinator.extraEnv[0].value=false",
    ];
    assert!(!rendered_notes(&false_args).contains("Task network policies are on"));
}

/// A key-sorted text form of a YAML value (maps ordered by key), so renderers that order keys differently agree.
fn canonical_yaml(v: &serde_yaml::Value) -> String {
    match v {
        serde_yaml::Value::Mapping(m) => {
            let mut items: Vec<(String, String)> = m
                .iter()
                .map(|(k, v)| (canonical_yaml(k), canonical_yaml(v)))
                .collect();
            items.sort();
            format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|(k, v)| format!("{k}:{v}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        serde_yaml::Value::Sequence(s) => format!(
            "[{}]",
            s.iter().map(canonical_yaml).collect::<Vec<_>>().join(",")
        ),
        other => format!("{other:?}"),
    }
}

const RULES_SHA256: &str = "10ee85783bd335f559ef0c8c16f767a2aaa045f2c7983b3e14d4bfbd87b740d0";

#[test]
fn no_new_rbac_or_network_policy_rule() {
    use sha2::Digest;
    // The Role, ClusterRole, binding and NetworkPolicy objects the install ships. This task adds environment variables only:
    // the set of names is pinned, and neither new variable appears in any of these objects.
    const KINDS: [&str; 5] = [
        "Role",
        "ClusterRole",
        "RoleBinding",
        "ClusterRoleBinding",
        "NetworkPolicy",
    ];
    const PINNED: [&str; 20] = [
        "ClusterRole/kubeclaw-broker-dns",
        "ClusterRole/kubeclaw-restricted-dns",
        "ClusterRoleBinding/kubeclaw-broker-dns",
        "ClusterRoleBinding/kubeclaw-coordinator-auth-delegator",
        "ClusterRoleBinding/kubeclaw-restricted-dns",
        "NetworkPolicy/broker-dns-egress",
        "NetworkPolicy/broker-dns-ingress",
        "NetworkPolicy/broker-egress",
        "NetworkPolicy/broker-ingress",
        "NetworkPolicy/coordinator-egress",
        "NetworkPolicy/coordinator-gateway-ingress",
        "NetworkPolicy/kubeclaw-sandbox-deny",
        "NetworkPolicy/kubeclaw-workload-egress",
        "NetworkPolicy/kubeclaw-workload-t1-egress",
        "NetworkPolicy/postgres-egress",
        "NetworkPolicy/postgres-ingress",
        "NetworkPolicy/restricted-dns-egress",
        "NetworkPolicy/restricted-dns-ingress",
        "Role/coordinator-jobs",
        "RoleBinding/coordinator-jobs",
    ];
    let set_of = |rendered: &str| -> (Vec<String>, String) {
        let docs: Vec<_> = yaml_docs(rendered)
            .into_iter()
            .filter(|d| KINDS.contains(&d["kind"].as_str().unwrap_or("")))
            .collect();
        let mut names: Vec<String> = docs
            .iter()
            .map(|d| {
                format!(
                    "{}/{}",
                    d["kind"].as_str().unwrap(),
                    d["metadata"]["name"].as_str().unwrap()
                )
            })
            .collect();
        names.sort();
        let mut parts: Vec<String> = docs
            .iter()
            .map(|d| {
                let mut s = format!(
                    "{}/{}",
                    d["kind"].as_str().unwrap(),
                    d["metadata"]["name"].as_str().unwrap()
                );
                for k in ["rules", "roleRef", "subjects", "spec"] {
                    s.push_str(&format!("|{k}={}", canonical_yaml(&d[k])));
                }
                s
            })
            .collect();
        parts.sort();
        (names, parts.join("\n"))
    };
    for (label, rendered) in [
        ("kustomize", kustomize("deploy/overlays/production")),
        ("chart", helm_render(&[], None)),
    ] {
        let (names, text) = set_of(&rendered);
        assert_eq!(names, PINNED, "{label}");
        assert!(
            !text.contains("POD_BINDING") && !text.contains("GRACE_SECONDS"),
            "{label}"
        );
        // The rules, role references, subjects and policy specs themselves: any added or changed rule moves the digest.
        let digest = hex::encode(sha2::Sha256::digest(text.as_bytes()));
        assert_eq!(
            digest, RULES_SHA256,
            "{label}: the RBAC and NetworkPolicy rules changed"
        );
    }
}

/// The value of the coordinator env var `name` in a rendered Deployment document (the line after `- name: <name>`).
fn env_line_value<'a>(doc: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!("- name: {name}\n");
    let at = doc.find(&marker)? + marker.len();
    doc[at..].lines().next()?.trim().strip_prefix("value: ")
}

/// docs/specs/2026-12-30-v2-run-file-export.md 5.1: the e2e overlay turns the exports component on and points it at the Garage fixture:
/// every placeholder is replaced (each variable once), the keys still come from the Secret harness_garage_up writes, and the export egress
/// rule names the Garage pods on the pod port instead of the documentation CIDR.
#[test]
fn e2e_manifests_point_the_exports_component_at_the_garage_fixture() {
    let rendered = kustomize("e2e/manifests");
    let coord = deployment_doc(&rendered, "coordinator");
    for (name, want) in [
        ("KUBECLAW_EXPORTS", "\"true\""),
        (
            "KUBECLAW_EXPORT_S3_ENDPOINT",
            "http://kubeclaw-garage.kubeclaw-e2e.svc.cluster.local:3900",
        ),
        ("KUBECLAW_EXPORT_S3_REGION", "garage"),
        ("KUBECLAW_EXPORT_S3_BUCKET", "kubeclaw-exports"),
    ] {
        assert_eq!(env_line_value(coord, name), Some(want), "{name}");
        assert_eq!(
            coord.matches(&format!("- name: {name}\n")).count(),
            1,
            "{name} once"
        );
    }
    assert!(
        !coord.contains("REPLACE-") && !coord.contains("object-store.example.com"),
        "a placeholder is left"
    );
    for key in [
        "KUBECLAW_EXPORT_S3_ACCESS_KEY_ID",
        "KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY",
    ] {
        let at = coord
            .find(&format!("- name: {key}\n"))
            .unwrap_or_else(|| panic!("{key}"));
        assert!(
            coord[at..].contains("name: export-bucket-credentials"),
            "{key}"
        );
    }
    assert!(
        !coord.contains("KUBECLAW_EXPORT_RETAIN_SECONDS"),
        "retention keeps the coordinator's default"
    );
    let egress = rules(policy_doc(&rendered, "coordinator-export-egress"), "egress");
    assert_eq!(egress.len(), 1, "{egress:?}");
    assert!(
        egress[0].contains("app: kubeclaw-garage") && egress[0].contains("port: 3900"),
        "{}",
        egress[0]
    );
    assert!(
        !egress[0].contains("ipBlock") && !egress[0].contains("192.0.2.0"),
        "{}",
        egress[0]
    );
    // The fixture itself: digest-pinned Garage, admitted from the coordinator only.
    let garage = deployment_doc(&rendered, "kubeclaw-garage");
    assert!(
        garage.contains("image: dxflrs/garage:v2.6.0@sha256:"),
        "{garage}"
    );
    let ingress = rules(policy_doc(&rendered, "kubeclaw-garage"), "ingress");
    assert_eq!(ingress.len(), 1, "{ingress:?}");
    assert!(
        ingress[0].contains("app: coordinator") && ingress[0].contains("port: 3900"),
        "{}",
        ingress[0]
    );
    // The production overlay carries none of it.
    let prod = kustomize("deploy/overlays/production");
    assert!(!prod.contains("KUBECLAW_EXPORTS") && !prod.contains("kubeclaw-garage"));
}

// The e2e layers `e2e/with-hubble/*` (harness_layer_dir): each e2e overlay plus the Cilium flow reader, and nothing else.
#[test]
fn the_with_hubble_layers_add_only_the_flow_reader_to_each_e2e_overlay() {
    for overlay in [
        "manifests",
        "manifests-replicas",
        "manifests-ha",
        "manifests-envoy",
    ] {
        let bare = yaml_docs(&kustomize(&format!("e2e/{overlay}")));
        let layer = yaml_docs(&kustomize(&format!("e2e/with-hubble/{overlay}")));
        let (bare_keys, layer_keys) = (object_keys(&bare), object_keys(&layer));
        assert!(
            bare_keys.is_subset(&layer_keys),
            "{overlay}: the layer drops objects of the overlay"
        );
        let added: std::collections::BTreeSet<String> =
            layer_keys.difference(&bare_keys).cloned().collect();
        let want: std::collections::BTreeSet<String> = [
            "Namespace/kubeclaw-flow-reader",
            "ServiceAccount/kubeclaw-flow-reader",
            "Role/kubeclaw-flow-reader",
            "RoleBinding/kubeclaw-flow-reader",
            "DaemonSet/kubeclaw-flow-reader",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(added, want, "{overlay}");
        // The reader runs the e2e build, in its own namespace; the install stays in kubeclaw-e2e.
        let ds = find_obj(&layer, "DaemonSet", "kubeclaw-flow-reader");
        assert_eq!(
            ds["metadata"]["namespace"].as_str(),
            Some("kubeclaw-flow-reader"),
            "{overlay}"
        );
        assert_eq!(
            pod_spec(&ds)["containers"][0]["image"].as_str(),
            Some("kubeclaw-flow-reader:e2e"),
            "{overlay}"
        );
        let coordinator = find_obj(&layer, "Deployment", "coordinator");
        assert_eq!(
            coordinator["metadata"]["namespace"].as_str(),
            Some("kubeclaw-e2e"),
            "{overlay}"
        );
        assert_eq!(
            find_obj(&layer, "Role", "kubeclaw-flow-reader")["metadata"]["namespace"].as_str(),
            Some("kubeclaw-e2e"),
            "{overlay}"
        );
        let env = pod_spec(&coordinator)["containers"][0]["env"].clone();
        assert!(
            env.as_sequence()
                .unwrap()
                .iter()
                .any(|e| e["name"].as_str() == Some("KUBECLAW_FLOW_READER_SERVICE_ACCOUNT")),
            "{overlay}: the coordinator lacks the reader's service account"
        );
        let ingress = find_obj(&layer, "NetworkPolicy", "coordinator-gateway-ingress");
        let opens_9003 = ingress["spec"]["ingress"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|r| {
                r["from"][0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"]
                    .as_str()
                    == Some("kubeclaw-flow-reader")
                    && r["ports"][0]["port"].as_i64() == Some(9003)
            });
        assert!(
            opens_9003,
            "{overlay}: no ingress rule for the reader on 9003"
        );
        // Nothing else about the bare overlay's coordinator changed: the same replicas and strategy.
        let bare_c = find_obj(&bare, "Deployment", "coordinator");
        assert_eq!(
            bare_c["spec"]["replicas"], coordinator["spec"]["replicas"],
            "{overlay}"
        );
        assert_eq!(
            bare_c["spec"]["strategy"], coordinator["spec"]["strategy"],
            "{overlay}"
        );
    }
}

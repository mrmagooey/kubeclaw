// Renders deploy/overlays/production with `kubectl kustomize` -- no
// cluster needed (spec §4's "unit" level: there is no Rust unit for
// manifests, so this is that level's stand-in). Also renders
// e2e/manifests as a positive control (the fixture objects it expects
// ARE present there).
use std::process::Command;

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn kustomize(rel_path: &str) -> String {
    let out = Command::new("kubectl")
        .args(["kustomize", rel_path])
        .current_dir(repo_root())
        .output()
        .expect("failed to spawn kubectl kustomize -- is kubectl on PATH?");
    assert!(
        out.status.success(),
        "kubectl kustomize {rel_path} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("kustomize output is valid UTF-8")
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
fn production_overlay_uses_ifnotpresent_not_never() {
    let rendered = kustomize("deploy/overlays/production");
    assert!(
        !rendered.contains("imagePullPolicy: Never"),
        "found imagePullPolicy: Never in the production render"
    );
    assert!(rendered.contains("imagePullPolicy: IfNotPresent"));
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
    assert!(rendered.contains("claimName: postgres-data"));
    assert!(
        !rendered.contains("emptyDir"),
        "postgres still mounts an emptyDir in the production render"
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
    assert!(rendered.contains("namespace: kubeclaw\n") || rendered.contains("namespace: kubeclaw"));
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

/// Integration level (spec §4): confirms the API server actually accepts
/// the production overlay's objects, not just that kustomize can render
/// them. Runs against the live e2e cluster's `kubeclaw` namespace,
/// created idempotently for this purpose (dry-run=server still requires
/// the target namespace to exist -- NamespaceLifecycle admission rejects
/// otherwise). --dry-run=server never persists anything past this call.
#[test]
fn production_overlay_passes_a_server_side_dry_run() {
    let ns_create = Command::new("kubectl")
        .args([
            "create",
            "namespace",
            "kubeclaw",
            "--dry-run=client",
            "-o",
            "yaml",
        ])
        .output()
        .expect("failed to spawn kubectl create namespace");
    let apply_ns = Command::new("kubectl")
        .args(["apply", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn();
    // Idempotent: if `kubeclaw` already exists on this shared cluster
    // (another test run, or an operator's own install), this is a no-op.
    if let Ok(mut child) = apply_ns {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&ns_create.stdout)
            .unwrap();
        child.wait().ok();
    }

    let rendered = kustomize("deploy/overlays/production");
    // The production overlay's images are unresolvable placeholders
    // (REGISTRY/CHANGEME, Step 3) -- fine for a schema/admission
    // dry-run, which never pulls an image, only validates the object.
    let mut apply = Command::new("kubectl")
        .args(["apply", "--dry-run=server", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn kubectl apply --dry-run=server");
    {
        use std::io::Write;
        apply
            .stdin
            .take()
            .unwrap()
            .write_all(rendered.as_bytes())
            .unwrap();
    }
    let out = apply.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "server-side dry-run of the production overlay failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
